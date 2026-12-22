import AppKit
import Foundation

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
    /// Runtime engine kill switch; changing it preserves the open transcript.
    @Published var reconcilesBottomVisibility = true
    /// Default engine answer when no chat service and no recorded startup error
    /// exist (`NOT_RUNNING` in `engine/app/src/app/coordinator_chat.rs`).
    static let defaultNotRunningReason = "the chat backend is not running"
    /// Publish cadence for the streaming tail: slow enough that markdown
    /// re-rendering stays cheap, fast enough that streaming still feels live.
    static let defaultPublishInterval: Duration = .milliseconds(125)
    /// Default number of durable historical items requested per `FetchHistory` page.
    static let defaultHistoryPageSize: UInt32 = 100

    @Published private(set) var generation: String? {
        didSet {
            if generation != oldValue {
                loggedUnrecognizedSourceIds.removeAll()
                checkedExternalBoundaryVersions.removeAll()
                cachedTimelineEntries = nil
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
            cachedTimelineEntries = nil
            if !updatingUnownedItem { syncLiveAgentBoxes() }
            if hasUncheckedResolvedExternalBoundary() {
                logUnrecognizedSources(in: transcriptItems)
            }
        }
    }
    /// Archived cross-session items loaded from `FetchHistory` or preserved
    /// from earlier live generations across restarts, resets, rotations, and
    /// driver switches.
    @Published private(set) var historyItems: [CoordinatorChatHistoricalItem] = [] {
        didSet {
            cachedTimelineEntries = nil
            cachedHistoricalSessionItems = nil
            cachedHistoricalKnownAgentsBySession = nil
        }
    }
    /// Session-boundary provenance keyed by canonical `sessionId`.
    @Published private(set) var sessionDividersById: [String: CoordinatorChatSessionDivider] = [:] {
        didSet {
            cachedTimelineEntries = nil
        }
    }
    /// Opaque keyset pagination cursor for fetching the next older history page.
    @Published private(set) var historyNextCursor: String?
    /// True while a top-of-scroll `FetchHistory` page is in flight.
    @Published private(set) var isLoadingOlderHistory = false
    /// True after the initial recent cross-session `FetchHistory` page settled.
    @Published private(set) var hasCompletedInitialHistoryFetch = false
    /// Inline top-of-list error when loading an older history page failed.
    @Published private(set) var historyLoadError: String?
    /// Optional product scope for `FetchHistory` (`nil` = full cross-session timeline).
    @Published private(set) var historyProductId: String?
    /// Incremented whenever older history entries are prepended above existing
    /// rendered rows so the scroll container preserves viewport anchor offset.
    @Published private(set) var historyPrependVersion: UInt64 = 0
    /// Thread the timeline is filtered to. `nil` is the unfiltered chat.
    @Published var activeFilterThreadID: String?
    /// `FetchHistory { thread_id }` pages for the active filter. Unfiltered
    /// `historyItems` stay loaded underneath so clearing the filter is instant.
    @Published var filteredHistoryItems: [CoordinatorChatHistoricalItem] = [] {
        didSet {
            cachedTimelineEntries = nil
            cachedHistoricalSessionItems = nil
            cachedHistoricalKnownAgentsBySession = nil
        }
    }
    @Published var filteredHistoryNextCursor: String?
    /// Bumped when `item_threads` change so Equatable rows redraw their pills.
    @Published var threadTagRevision: UInt64 = 0
    /// One-shot instruction for `CoordinatorChatScrollFollowing`.
    @Published var pendingScrollJump: CoordinatorChatScrollJump?
    var hasCompletedInitialFilteredHistoryFetch = false
    var optimisticFilterItemUidsByThread: [String: Set<String>] = [:]
    var optimisticStreamingTurn: (threadId: String, afterSeq: UInt64)?
    var unfilteredScrollSnapshot: CoordinatorChatUnfilteredScrollSnapshot?
    var seekingFullChatEntryID: String?
    var fullChatSeekPagesRemaining = 0
    var isViewportFollowing = true

    var hasMoreHistory: Bool { displayedHistoryNextCursor != nil }
    var canLoadOlderHistory: Bool {
        hasMoreHistory && !isLoadingOlderHistory && isConnected && isAppRegistered
    }

    private var cachedTranscriptItems: [CoordinatorChatItem]?
    private var cachedKnownAgentsByIdentity: [String: CoordinatorChatAgentItem]?
    private var cachedTimelineEntries: [CoordinatorChatTimelineEntry]? {
        didSet { cachedTimelineSegments = nil }
    }
    private var cachedTimelineSegments: [CoordinatorChatTimelineSegment]?
    private let messageSizeCache = CoordinatorChatMessageSizeCache()
    private var updatingUnownedItem = false
    private var cachedHistoricalSessionItems: [String: [CoordinatorChatItem]]?
    private var cachedHistoricalKnownAgentsBySession: [String: [String: CoordinatorChatAgentItem]]?
    private var liveAgentBoxesByItemId: [String: CoordinatorChatLiveAgentBox] = [:]
    private var loggedUnrecognizedSourceIds: Set<String> = []
    private var checkedExternalBoundaryVersions: [String: UInt64] = [:]
    private(set) var transcriptBuildCount = 0

    /// Injectable sink for unrecognized inbound source diagnostics (defaults to OSLog).
    var onUnrecognizedSource: (CoordinatorChatTurnBoundaryItem) -> Void = CoordinatorChatTurnSource.logUnrecognized

    /// Live-generation items rendered in the transcript list. Context-usage
    /// updates are internal telemetry (surfaced in the status footer via
    /// `state.usage`) and must not appear as transcript rows.
    var transcriptItems: [CoordinatorChatItem] {
        if let cachedTranscriptItems { return cachedTranscriptItems }
        let transcript = buildTranscriptItems()
        cachedTranscriptItems = transcript
        return transcript
    }

    /// Unified cross-session timeline rendered by `CoordinatorChatPanel`,
    /// combining older archived sessions, session-boundary and compaction
    /// dividers, and the live generation's items without duplicate IDs.
    var timelineEntries: [CoordinatorChatTimelineEntry] {
        if let cachedTimelineEntries { return cachedTimelineEntries }
        let entries = buildTimelineEntries()
        cachedTimelineEntries = entries
        return entries
    }

    var timelineSegments: [CoordinatorChatTimelineSegment] {
        if let cachedTimelineSegments { return cachedTimelineSegments }
        let segments = messageSizeCache.segments(of: timelineEntries)
        cachedTimelineSegments = segments
        return segments
    }

    /// Resolves nested agent tool/child items for either a live or historical row.
    func agentDescendants(of entry: CoordinatorChatTimelineItem) -> [CoordinatorChatItem] {
        guard entry.item.agent != nil else { return [] }
        if entry.isLive {
            return agentDescendants(of: entry.item)
        }
        let sessionItems = historicalItemsBySession()[entry.sessionId] ?? []
        return CoordinatorChatAgentItem.descendants(of: entry.item, in: sessionItems)
    }

    func liveAgentBox(for item: CoordinatorChatItem) -> CoordinatorChatLiveAgentBox? {
        guard let agent = item.agent else { return nil }
        if let existing = liveAgentBoxesByItemId[item.id] {
            return existing
        }
        let box = CoordinatorChatLiveAgentBox(
            item: item,
            agent: agent,
            descendants: agentDescendants(of: item)
        )
        liveAgentBoxesByItemId[item.id] = box
        return box
    }

    private func syncLiveAgentBoxes() {
        guard !liveAgentBoxesByItemId.isEmpty else { return }
        if items.isEmpty {
            liveAgentBoxesByItemId.removeAll()
            return
        }
        var itemsById: [String: CoordinatorChatItem] = [:]
        var agentsByItemId: [String: CoordinatorChatAgentItem] = [:]
        var rootsByOwner: [String: Set<String>] = [:]
        itemsById.reserveCapacity(items.count)
        for item in items {
            itemsById[item.id] = item
            if let agent = item.agent {
                agentsByItemId[item.id] = agent
                if liveAgentBoxesByItemId[item.id] != nil {
                    rootsByOwner[agent.sessionId, default: []].insert(item.id)
                }
            }
        }
        // Propagate interested roots in transcript order, matching descendants'
        // ordering and ownership rules without rescanning all items per box.
        var descendantsByRoot: [String: [CoordinatorChatItem]] = [:]
        for item in items {
            guard let owner = item.owningAgentId, let roots = rootsByOwner[owner] else { continue }
            for root in roots where root != item.id {
                descendantsByRoot[root, default: []].append(item)
                if let child = agentsByItemId[item.id] {
                    rootsByOwner[child.sessionId, default: []].insert(root)
                }
            }
        }
        for (itemId, box) in liveAgentBoxesByItemId {
            guard let current = itemsById[itemId], let currentAgent = agentsByItemId[itemId] else {
                liveAgentBoxesByItemId.removeValue(forKey: itemId)
                continue
            }
            if box.item != current {
                box.item = current
            }
            if box.agent != currentAgent {
                box.agent = currentAgent
            }
            let nextDescendants = descendantsByRoot[itemId] ?? []
            if box.descendants != nextDescendants {
                box.descendants = nextDescendants
            }
        }
    }

    /// Resolves the known background agent for a standalone `.peer` message in
    /// either a live or historical session.
    func peerAgent(for entry: CoordinatorChatTimelineItem) -> CoordinatorChatAgentItem? {
        if entry.isLive {
            return peerAgent(for: entry.item)
        }
        guard case let .message(message) = entry.item.kind,
              message.role == .peer,
              let sender = message.sender?.trimmingCharacters(in: .whitespacesAndNewlines),
              !sender.isEmpty
        else { return nil }
        return historicalKnownAgents(forSession: entry.sessionId)[sender]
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
        AppIdleMeasurement.active?.work["transcript_build", default: 0] += 1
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
    @Published private(set) var streamingDisplay: CoordinatorChatStreamingDisplay? {
        didSet {
            if items.isEmpty && !historyItems.isEmpty && (streamingDisplay == nil) != (oldValue == nil) {
                cachedTimelineEntries = nil
            }
        }
    }
    @Published private(set) var failureReason: String?
    @Published private(set) var isBackendActive = false {
        didSet {
            if isBackendActive != oldValue && items.isEmpty && !historyItems.isEmpty {
                cachedTimelineEntries = nil
            }
        }
    }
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
    @Published private(set) var outgoing: [CoordinatorChatOutgoingMessage] = [] {
        didSet {
            if items.isEmpty && !historyItems.isEmpty && outgoing.isEmpty != oldValue.isEmpty {
                cachedTimelineEntries = nil
            }
        }
    }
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
    /// Fetches a cursor-paginated cross-session history page `(beforeCursor, productId, limit)`.
    var fetchHistory: (String?, String?, UInt32) -> String? = { _, _, _ in nil }
    /// Page size passed to `fetchHistory` requests (overridable in tests).
    var historyPageSize: UInt32 = CoordinatorChatModel.defaultHistoryPageSize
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
    var sendMessage: (String, String, [CoordinatorChatSendAttachment], String?) -> String? = { _, _, _, _ in nil }
    /// Asks the engine to cancel the in-flight turn; returns the request id.
    var cancelTurn: () -> String? = { nil }
    /// Sends `(permissionRequestId, optionId)` to the coordinator; returns the
    /// request id, or nil when the request could not be written.
    var answerPermissionRequest: (String, String) -> String? = { _, _ in nil }
    /// Produces the idempotency key for a send.
    var makeClientMessageId: () -> String = { UUID().uuidString }
    /// Reports composer draft presence to the engine for idle auto-upgrade gating.
    var reportDraftState: (Bool) -> Void = { _ in }

    /// Product-scoped threads behind the pane at the top of the panel. A
    /// separate observable so thread churn re-renders only the pane.
    let threads = CoordinatorThreadsModel()

    /// Scopes the Threads pane to the product the chooser is on. Clears the
    /// timeline filter when the new product does not own that thread.
    func setSelectedProduct(id: String?) {
        threads.setSelectedProduct(id)
        applyProductSwitchToThreadFilter(productId: id)
    }

    /// Resizes images that would otherwise be refused (limits overridable in tests).
    var attachmentPreparer = CoordinatorChatImagePreparer()
    /// The message whose images are being resized; shown as pending and not yet
    /// in the send ledger, so nothing can transmit the unresized files.
    private var preparingMessage: CoordinatorChatOutgoingMessage?
    private(set) var attachmentPreparationTask: Task<Void, Never>?

    /// True when the composer currently holds non-blank text or staged
    /// attachments, or a message is still being prepared. Reported to the engine so automatic idle upgrades never
    /// interrupt an unsent message.
    var hasUnsentDraft: Bool {
        !Self.isBlank(draft) || !draftAttachments.isEmpty || preparingMessage != nil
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

    enum HistoryFetchKind {
        case initial
        case olderPage
        case refreshLatest
    }

    struct PendingHistoryFetch {
        let requestId: String
        let kind: HistoryFetchKind
        let beforeCursor: String?
        let productId: String?
        let threadId: String?
    }

    private var pendingFetchRequestId: String?
    private var pendingFetchAfterSeq: UInt64 = 0
    private var needsFollowUpFetch = false
    private var supersededFetchRequestIds: Set<String> = []
    var pendingHistoryFetch: PendingHistoryFetch?
    private var supersededHistoryFetchRequestIds: Set<String> = []
    /// Synthetic session dividers created client-side on live rollover before
    /// `WorkDb` returns authoritative provenance.
    private var syntheticSessionDividerIds: Set<String> = []
    /// Tie-breaker ordering for sessions that share timestamps (e.g. unit test
    /// rollovers with `tsMs == 0`): older paged sessions get lower indices,
    /// rolled-over live sessions get higher indices.
    private var sessionOrderById: [String: Int] = [:]
    private var nextForwardSessionOrder = 1
    private var nextBackwardSessionOrder = -1
    /// Generations whose authoritative session divider has been received from
    /// `WorkDb`. A generation is added only when a response actually carried
    /// its divider, never merely because a refresh was requested.
    private var refreshedDividerGenerations: Set<String> = []
    /// Divider refreshes sent per generation while its divider is still
    /// synthetic; bounded so an archiver that never persists cannot cause a
    /// request per item.
    private var dividerRefreshAttempts: [String: Int] = [:]
    private static let maxDividerRefreshAttempts = 5
    /// Consecutive pages that added no visible timeline entry (for example an
    /// older page made entirely of already-rendered live rows).
    var emptyHistoryPageHops = 0
    private static let maxEmptyHistoryPageHops = 10
    /// Latest rollover waiting for an active history fetch to settle.
    private var deferredHistoryRefreshGeneration: String?
    /// Pages fetched while closing a gap left by missed generations.
    private var refreshGapHops = 0
    private static let maxRefreshGapHops = 10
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
    private var messageWithdrawals = CoordinatorChatMessageWithdrawals()
    var withdrawMessage: (String, String) -> String? = { _, _ in nil }
    /// Backend of the latest `AttachCoordinatorPane`, if any.
    private var attachedBackend: CoordinatorBackend?
    /// True while a user-confirmed reset or driver switch is in flight so
    /// queued-but-unsent messages return cleanly to the composer when the new
    /// generation arrives, while unplanned restarts continue failing them.
    private var confirmedReplacementInFlight = false
    /// Set when a state push is applied while a fetch is in flight, so the
    /// older fetch snapshot does not overwrite the newer pushed state.
    private var statePushedSinceFetchRequest = false
    private var sendsAcceptedSinceFetchRequest: Set<String> = []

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
        threads.sessionRegistered()
        // Fetch once after registration so a startup failure recorded before
        // Subscribe arrived (or an already-running chat generation) is observed
        // immediately without waiting for the next push. Automatic resend of
        // pending messages waits for this fetch to settle the active generation.
        requestFetch(afterSeq: hasCompletedInitialFetch ? lastFetchedSeq : 0)
        requestInitialHistoryIfNeeded()
        resumeDeferredHistoryRefresh()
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
            requestInitialHistoryIfNeeded()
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
            supersedePendingHistoryFetch()
            isLoadingOlderHistory = false
            historyLoadError = nil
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
        threads.connectionLost()
        lastReportedDraftState = nil
        isSwitchingToTerminal = false
        isRecoveringDriverFailure = false
        pendingSwitchRequestId = nil
        attachedBackend = nil
        isLoadingBacklog = false
        isLoadingOlderHistory = false
        awaitingPostReconnectFetch = true
        supersedePendingFetch()
        supersedePendingHistoryFetch()
        needsFollowUpFetch = false
        pendingRevealRequestIds.removeAll()
        latestRevealRequestId = nil
        // Answers to requests on the dropped connection can no longer arrive.
        // Messages still waiting for an answer are reconciled against the fresh
        // post-reconnect fetch before resending in the matching generation.
        sendLedger.forgetRequests()
        messageWithdrawals.connectionLost()
        publishOutgoing()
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
        // Thread state is independent of the chat-backend guard: a kill-switch
        // flip, close, or product-scoped change missed during the gap must
        // still refetch even when chat itself is inactive.
        threads.refresh()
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

    // MARK: - Cross-Session History Pagination

    /// Fetches the next older page of durable history when a cursor is
    /// available and no history fetch is already running.
    @discardableResult
    func loadOlderHistoryIfNeeded() -> Bool {
        guard canLoadOlderHistory, let cursor = displayedHistoryNextCursor else { return false }
        if pendingHistoryFetch != nil { return false }
        return sendHistoryFetch(kind: .olderPage, beforeCursor: cursor, limit: historyPageSize)
    }

    /// Retries a failed older-history page fetch.
    @discardableResult
    func retryOlderHistoryLoad() -> Bool {
        historyLoadError = nil
        if displayedHistoryNextCursor != nil {
            return loadOlderHistoryIfNeeded()
        }
        return requestInitialHistoryIfNeeded(force: true)
    }

    /// Switches `FetchHistory` between the full cross-session timeline (`nil`)
    /// and a specific product's history (`productId`), reloading from the
    /// newest page.
    func setHistoryProductId(_ productId: String?) {
        let normalized = productId.flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 }
        guard historyProductId != normalized else { return }
        deferredHistoryRefreshGeneration = nil
        historyProductId = normalized
        supersedePendingHistoryFetch()
        historyItems = []
        resetFilteredHistoryStore()
        sessionDividersById = [:]
        syntheticSessionDividerIds = []
        sessionOrderById = [:]
        nextForwardSessionOrder = 1
        nextBackwardSessionOrder = -1
        historyNextCursor = nil
        hasCompletedInitialHistoryFetch = false
        isLoadingOlderHistory = false
        historyLoadError = nil
        requestInitialHistoryIfNeeded(force: true)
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
        canSend && draftAttachmentLimitMessage == nil && preparingMessage == nil
            && !draftAttachments.contains { $0.rejection == .conversionFailed }
            && (!Self.isBlank(draft) || !draftAttachments.isEmpty)
    }

    var draftAttachmentLimitMessage: String? {
        guard draftAttachments.count > CoordinatorChatImagePaths.maxAttachments else { return nil }
        return "Too many images (max \(CoordinatorChatImagePaths.maxAttachments)). Remove images before sending."
    }

    /// Names the images that resizing could not bring under the limits.
    var draftAttachmentOversizeMessage: String? {
        let names = draftAttachments.filter { $0.rejection == .stillTooLarge }.map(\.filename)
        guard !names.isEmpty else { return nil }
        let format = CoordinatorChatAttachmentRejectionReason.formatBytes
        return "Still too large after resizing: \(names.joined(separator: ", ")). "
            + "The limit is \(format(UInt64(attachmentPreparer.maxImageBytes))) per image and "
            + "\(format(UInt64(attachmentPreparer.maxTotalBytes))) per message."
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
        addDraftAttachments(added)
    }

    func addDraftAttachments(_ attachments: [CoordinatorChatDraftAttachment]) {
        let remaining = CoordinatorChatImagePaths.maxAttachments - draftAttachments.count
        guard remaining > 0, !attachments.isEmpty else { return }
        draftAttachments = Self.clearingOversizeMarks(draftAttachments) + attachments.prefix(remaining)
    }

    /// "Still too large" describes the set of images that was last prepared, so
    /// it is dropped as soon as that set changes.
    private static func clearingOversizeMarks(
        _ attachments: [CoordinatorChatDraftAttachment]
    ) -> [CoordinatorChatDraftAttachment] {
        attachments.map { attachment in
            var copy = attachment
            if copy.rejection == .stillTooLarge {
                copy.rejection = nil
            }
            return copy
        }
    }

    func removeDraftAttachment(id: String) {
        guard let index = draftAttachments.firstIndex(where: { $0.id == id }) else { return }
        var remaining = draftAttachments
        let removed = remaining.remove(at: index)
        draftAttachments = Self.clearingOversizeMarks(remaining)
        CoordinatorChatImageStaging.removeIfStaged([removed])
    }

    /// The one send operation, shared by the composer and Ideas "Send to
    /// Coordinator". `text` goes to the coordinator exactly as given, so a
    /// message beginning with a slash is a slash command's text, unchanged.
    /// The message shows at once as pending. Returns false, leaving no trace,
    /// when the chat backend is not live, the request could not be written, or
    /// an earlier message is still being prepared (nothing may overtake it).
    /// Images over the limits are resized first, off the main thread; the
    /// message stays pending meanwhile and returns to the composer on failure.
    @discardableResult
    func send(text: String, attachments: [CoordinatorChatDraftAttachment] = []) -> Bool {
        guard canSend, !attachments.contains(where: { $0.rejection == .conversionFailed }),
              attachments.count <= CoordinatorChatImagePaths.maxAttachments,
              preparingMessage == nil,
              !Self.isBlank(text) || !attachments.isEmpty else { return false }
        let clientMessageId = makeClientMessageId()
        if attachmentPreparer.needsPreparation(attachments) {
            prepareThenTransmit(CoordinatorChatOutgoingMessage(
                clientMessageId: clientMessageId,
                text: text,
                status: .pending,
                attachments: attachments,
                threadId: activeFilterThreadID
            ))
            return true
        }
        let sendGeneration = awaitingPostReconnectFetch ? nil : generation
        let capturedThreadId = activeFilterThreadID
        sendLedger.beginSend(
            clientMessageId: clientMessageId,
            text: text,
            attachments: attachments,
            generation: sendGeneration,
            threadId: capturedThreadId
        )
        let payload = attachments.map(\.sendAttachment)
        guard let requestId = sendMessage(text, clientMessageId, payload, capturedThreadId) else {
            sendLedger.remove(clientMessageId: clientMessageId)
            return false
        }
        sendLedger.bind(requestId: requestId, to: clientMessageId)
        sendScrollVersion &+= 1
        publishOutgoing()
        return true
    }

    private func prepareThenTransmit(_ message: CoordinatorChatOutgoingMessage) {
        preparingMessage = message
        let submittedGeneration = generation
        let preparer = attachmentPreparer
        let attachments = message.attachments
        sendScrollVersion &+= 1
        publishOutgoing()
        attachmentPreparationTask = Task { [weak self] in
            let output = await Task.detached(priority: .userInitiated) {
                preparer.prepare(attachments)
            }.value
            self?.finishPreparation(of: message, output: output, submittedGeneration: submittedGeneration)
        }
    }

    private func finishPreparation(
        of message: CoordinatorChatOutgoingMessage,
        output: CoordinatorChatImagePreparer.Output,
        submittedGeneration: String?
    ) {
        let originals = Set(message.attachments.map(\.fileURL))
        let generated = output.attachments.filter { !originals.contains($0.fileURL) }
        // Stop may have withdrawn this message, and a newer one may be preparing.
        guard preparingMessage?.clientMessageId == message.clientMessageId else {
            CoordinatorChatImageStaging.removeIfStaged(generated)
            return
        }
        preparingMessage = nil
        attachmentPreparationTask = nil
        let replaced = submittedGeneration != nil && submittedGeneration != generation
        if !output.oversized.isEmpty || replaced {
            // Hand the originals back; nothing was sent.
            var restored = message.attachments
            for index in output.oversized {
                restored[index].rejection = .stillTooLarge
            }
            CoordinatorChatImageStaging.removeIfStaged(generated)
            returnUnsentToComposer(message, attachments: restored)
            return
        }
        let used = Set(output.attachments.map(\.fileURL))
        CoordinatorChatImageStaging.removeIfStaged(message.attachments.filter { !used.contains($0.fileURL) })
        var prepared = message
        prepared.attachments = output.attachments
        if canSend {
            transmit(prepared)
        } else {
            sendLedger.beginSend(
                clientMessageId: prepared.clientMessageId,
                text: prepared.text,
                attachments: prepared.attachments,
                threadId: prepared.threadId
            )
            sendLedger.markFailed(
                clientMessageId: prepared.clientMessageId,
                reason: sendUnavailableReason ?? "The coordinator chat is not running."
            )
            publishOutgoing()
        }
        reportDraftStateIfChanged()
    }

    /// Hands a message that was never transmitted back to the composer.
    private func returnUnsentToComposer(
        _ message: CoordinatorChatOutgoingMessage,
        attachments: [CoordinatorChatDraftAttachment]
    ) {
        draft = Self.prependingToDraft(message.text, to: draft)
        restoreDraftAttachments(attachments, clearingRejections: false)
        publishOutgoing()
    }

    /// Returns the message still being prepared, if any, to the composer. Its
    /// preparation finishes later and only discards what it generated.
    private func withdrawPreparingMessage() {
        guard let message = preparingMessage else { return }
        preparingMessage = nil
        attachmentPreparationTask = nil
        returnUnsentToComposer(message, attachments: message.attachments)
    }

    /// A missing reply triggers authoritative reconciliation without assuming success.
    private func transmitWithdrawal(generation: String, clientMessageId: String) -> String? {
        guard let requestId = withdrawMessage(generation, clientMessageId) else { return nil }
        let clock = self.clock
        Task { [weak self] in
            try? await clock.sleep(.seconds(10))
            guard !Task.isCancelled, let self,
                  messageWithdrawals.fail(requestId: requestId, reason: "Cancellation was not confirmed. Checking the queue; retry if still waiting.") else { return }
            publishOutgoing()
            requestFetch(afterSeq: 0)
        }
        return requestId
    }

    func cancelQueuedMessage(clientMessageId: String) {
        guard isAppRegistered, !awaitingPostReconnectFetch,
              let message = sendLedger.message(clientMessageId: clientMessageId),
              message.status == .queued,
              let targetGeneration = message.generation ?? generation else { return }
        messageWithdrawals.begin(message: message, generation: targetGeneration, send: transmitWithdrawal)
        publishOutgoing()
    }

    /// Sends a failed message again under the same client message id.
    func retrySend(clientMessageId: String) {
        // A retry must not overtake the message being prepared.
        guard preparingMessage == nil,
              let message = sendLedger.message(clientMessageId: clientMessageId), message.status.isFailed else {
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

    /// Stops the turn in flight. A message still being prepared comes back into
    /// the composer at once, and messages still queued behind the turn when the
    /// engine answers. Returns whether a stop was sent;
    /// false means nothing was running (Escape then keeps its usual meaning).
    @discardableResult
    func requestStop() -> Bool {
        guard isConnected, !isStopPending, statusSummary.canStop else { return false }
        stopErrorMessage = nil
        withdrawPreparingMessage()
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
            generation: sendGeneration,
            threadId: message.threadId
        )
        let payload = message.attachments.map(\.sendAttachment)
        if let requestId = sendMessage(message.text, message.clientMessageId, payload, message.threadId) {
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
        let messages = messageWithdrawals.decorate(sendLedger.messages) + [preparingMessage].compactMap { $0 }
        guard messages != outgoing else { return }
        outgoing = messages
        if let filter = activeFilterThreadID {
            if outgoing.contains(where: { $0.threadId == filter }) {
                bumpScrollVersion()
            }
        } else {
            bumpScrollVersion()
        }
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
        draftAttachments = restored + Self.clearingOversizeMarks(draftAttachments)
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
        if messageWithdrawals.fail(requestId: requestId, reason: Self.cleanSendError(message)) {
            publishOutgoing()
            requestFetch(afterSeq: 0)
            return true
        }
        if threads.handleRequestError(message, requestId: requestId) {
            return true
        }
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
                revealErrorMessage = cleanRevealErrorMessage(message)
                revealChoices = []
            }
            return true
        }
        if let requestId, supersededFetchRequestIds.remove(requestId) != nil {
            return true
        }
        if let requestId, supersededHistoryFetchRequestIds.remove(requestId) != nil {
            return true
        }
        if let requestId, let pendingHistory = pendingHistoryFetch, pendingHistory.requestId == requestId {
            preserveInterruptedHistoryGap(pendingHistory)
            pendingHistoryFetch = nil
            isLoadingOlderHistory = false
            resumeDeferredHistoryRefresh()
            switch pendingHistory.kind {
            case .initial, .olderPage:
                historyLoadError = Self.cleanHistoryError(message)
            case .refreshLatest:
                // A refresh that doubles as the first hydration has nothing
                // else to fall back on, so it must be retryable.
                if !hasCompletedInitialHistoryFetch {
                    historyLoadError = Self.cleanHistoryError(message)
                }
            }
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
        // Thread pushes describe the overlay, not the live generation, so they
        // never take part in generation rollover or gap handling.
        if case let .threads(upserted, removedIds, itemThreads, threadsEnabled) = event.update {
            threads.applyUpdate(
                upserted: upserted,
                removedIds: removedIds,
                itemThreads: itemThreads,
                threadsEnabled: threadsEnabled
            )
            retireOptimisticFilterTags(for: itemThreads)
            invalidateThreadFilterCaches()
            clearThreadFilterIfDisabled()
            markSeenIfViewingFilteredThread()
            return
        }
        if CoordinatorChatFollowState.traceEnabled {
            switch event.update {
            case let .item(item): CoordinatorChatFollowState.emitTrace("CHAT_MODEL item id=\(item.id) seq=\(item.updatedSeq) scrollVersion=\(scrollVersion)")
            case let .delta(delta): CoordinatorChatFollowState.emitTrace("CHAT_MODEL delta id=\(delta.itemId) seq=\(delta.seq) scrollVersion=\(scrollVersion)")
            case .state: CoordinatorChatFollowState.emitTrace("CHAT_MODEL state scrollVersion=\(scrollVersion)")
            case .threads: break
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
            if !event.generation.isEmpty, !isBackendActive {
                isBackendActive = true
            }
            applyItem(item)
        case let .delta(delta):
            if generation == nil, !event.generation.isEmpty {
                generation = event.generation
            }
            if !isBackendActive { isBackendActive = true }
            applyDelta(delta)
        case let .state(state):
            applyState(state, generation: event.generation)
        case .threads:
            break // handled before generation bookkeeping above
        }
    }

    func apply(_ outcome: CoordinatorChatOutcome, requestId: String?) {
        // Send and Stop answers are never fetch answers; settle them before the
        // fetch bookkeeping below can mistake them for a superseded fetch.
        switch outcome {
        case let .messageWithdrawal(answerGeneration, id, status):
            if messageWithdrawals.apply(generation: answerGeneration, id: id, status: status, requestId: requestId),
               let removed = sendLedger.remove(clientMessageId: id) {
                CoordinatorChatImageStaging.removeIfStaged(removed.attachments)
            }
            publishOutgoing()
            if status != .withdrawn { requestFetch(afterSeq: 0) }
            return
        case let .sent(clientMessageId):
            sendLedger.markAccepted(clientMessageId: clientMessageId)
            messageWithdrawals.markAccepted(clientMessageId: clientMessageId)
            if pendingFetchRequestId != nil { sendsAcceptedSinceFetchRequest.insert(clientMessageId) }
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
        case let .history(page):
            threads.applyItemThreads(page.itemThreads)
            if !page.itemThreads.isEmpty {
                retireOptimisticFilterTags(for: page.itemThreads)
                invalidateThreadFilterCaches()
            }
            applyHistoryPage(page, requestId: requestId)
            return
        case let .threads(listed, threadsEnabled):
            threads.applyList(threads: listed, threadsEnabled: threadsEnabled, requestId: requestId)
            invalidateThreadFilterCaches()
            clearThreadFilterIfDisabled()
            markSeenIfViewingFilteredThread()
            return
        case let .backendNotRunning(reason):
            if messageWithdrawals.fail(requestId: requestId, reason: Self.cleanSendError(reason)) {
                publishOutgoing()
                return
            }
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
            threads.applyFetch(threads: snapshot.threads, itemThreads: snapshot.itemThreads)
            if !snapshot.itemThreads.isEmpty {
                retireOptimisticFilterTags(for: snapshot.itemThreads)
                invalidateThreadFilterCaches()
            }
            applyFetchSnapshot(snapshot, requestedAfterSeq: requestedAfterSeq)
        case let .backendNotRunning(reason):
            isLoadingBacklog = false
            needsFollowUpFetch = false
            awaitingPostReconnectFetch = false
            noteBackendNotRunning(reason: reason)
        case .messageWithdrawal, .sent, .attachmentsRejected, .cancelled, .permissionAnswered, .history, .threads:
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
        messageWithdrawals.enabled = true
        self.items = Self.sortedDeduplicated(items)
        self.historyItems = []
        self.sessionDividersById = [:]
        self.syntheticSessionDividerIds = []
        self.sessionOrderById = [:]
        self.nextForwardSessionOrder = 1
        self.nextBackwardSessionOrder = -1
        self.refreshedDividerGenerations = []
        self.dividerRefreshAttempts = [:]
        self.emptyHistoryPageHops = 0
        self.refreshGapHops = 0
        self.historyNextCursor = nil
        self.isLoadingOlderHistory = false
        self.hasCompletedInitialHistoryFetch = false
        self.historyLoadError = nil
        self.pendingHistoryFetch = nil
        self.supersededHistoryFetchRequestIds = []
        self.activeFilterThreadID = nil
        self.resetFilteredHistoryStore()
        self.optimisticFilterItemUidsByThread = [:]
        self.optimisticStreamingTurn = nil
        self.unfilteredScrollSnapshot = nil
        self.seekingFullChatEntryID = nil
        self.fullChatSeekPagesRemaining = 0
        self.pendingScrollJump = nil
        self.threadTagRevision = 0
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

    /// Populates multi-session archived history alongside the live generation
    /// for quiet screenshot captures and unit tests.
    func loadCrossSessionFixture(
        historyItems: [CoordinatorChatHistoricalItem],
        sessionDividers: [CoordinatorChatSessionDivider],
        nextCursor: String? = nil,
        liveGeneration: String = "fixture-gen-live",
        liveItems: [CoordinatorChatItem],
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
            sessionId: "fixture-session-live",
            usage: nil
        ),
        inProgress: CoordinatorChatInProgressMessage? = nil,
        isLoadingOlderHistory: Bool = false,
        historyLoadError: String? = nil
    ) {
        loadFixture(
            generation: liveGeneration,
            items: liveItems,
            state: state,
            inProgress: inProgress
        )
        var dividersById: [String: CoordinatorChatSessionDivider] = [:]
        for divider in sessionDividers {
            dividersById[divider.sessionId] = divider
        }
        self.sessionDividersById = dividersById
        self.historyItems = Self.deduplicatedHistorical(historyItems)
        self.historyNextCursor = nextCursor
        self.hasCompletedInitialHistoryFetch = true
        self.isLoadingOlderHistory = isLoadingOlderHistory
        self.historyLoadError = historyLoadError
        self.isAppRegistered = true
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
                attachments: message.attachments,
                threadId: message.threadId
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
        sendsAcceptedSinceFetchRequest.removeAll()
        if let pending = pendingFetchRequestId {
            supersededFetchRequestIds.insert(pending)
            pendingFetchRequestId = nil
        }
    }

    func resetHistoryFetchUiState(resetEmptyHops: Bool = false) {
        isLoadingOlderHistory = false
        historyLoadError = nil
        if resetEmptyHops {
            emptyHistoryPageHops = 0
        }
    }

    func supersedePendingHistoryFetch() {
        if let pending = pendingHistoryFetch {
            preserveInterruptedHistoryGap(pending)
            supersededHistoryFetchRequestIds.insert(pending.requestId)
            pendingHistoryFetch = nil
        }
    }

    private func preserveInterruptedHistoryGap(_ pending: PendingHistoryFetch) {
        if pending.kind == .refreshLatest, let cursor = pending.beforeCursor {
            // Keep the missing middle reachable through scroll-back even if a
            // subsequent newest-page refresh overlaps rows we already loaded.
            if pending.threadId != nil {
                filteredHistoryNextCursor = cursor
            } else {
                historyNextCursor = cursor
            }
            refreshGapHops = 0
        }
    }

    private func resumeDeferredHistoryRefresh() {
        guard pendingHistoryFetch == nil, let target = deferredHistoryRefreshGeneration else { return }
        deferredHistoryRefreshGeneration = nil
        requestLatestHistoryRefresh(forGeneration: target)
    }

    @discardableResult
    func requestInitialHistoryIfNeeded(force: Bool = false) -> Bool {
        guard isConnected, isAppRegistered else { return false }
        let alreadyFetched = activeFilterThreadID == nil
            ? hasCompletedInitialHistoryFetch
            : hasCompletedInitialFilteredHistoryFetch
        if !force && (alreadyFetched || pendingHistoryFetch != nil) {
            return false
        }
        if force {
            supersedePendingHistoryFetch()
        }
        return sendHistoryFetch(kind: .initial, beforeCursor: nil, limit: historyPageSize)
    }

    private func requestLatestHistoryRefresh(forGeneration targetGeneration: String) {
        guard isConnected, isAppRegistered, !targetGeneration.isEmpty else { return }
        // Never interrupt an active top-of-scroll older-page fetch.
        if pendingHistoryFetch != nil {
            deferredHistoryRefreshGeneration = targetGeneration
            return
        }
        let attempts = dividerRefreshAttempts[targetGeneration, default: 0]
        guard attempts < Self.maxDividerRefreshAttempts else { return }
        let refreshLimit = min(historyPageSize, 25)
        if sendHistoryFetch(kind: .refreshLatest, beforeCursor: nil, limit: refreshLimit) {
            dividerRefreshAttempts[targetGeneration] = attempts + 1
        }
    }

    private static func historyKey(_ entry: CoordinatorChatHistoricalItem) -> String {
        "\(entry.sessionId)|\(entry.item.id)"
    }

    @discardableResult
    func sendHistoryFetch(kind: HistoryFetchKind, beforeCursor: String?, limit: UInt32) -> Bool {
        guard isConnected, isAppRegistered else { return false }
        guard let reqId = fetchHistory(beforeCursor, historyProductId, limit) else { return false }
        pendingHistoryFetch = PendingHistoryFetch(
            requestId: reqId,
            kind: kind,
            beforeCursor: beforeCursor,
            productId: historyProductId,
            threadId: activeFilterThreadID
        )
        if kind == .olderPage {
            isLoadingOlderHistory = true
        }
        if kind != .refreshLatest {
            historyLoadError = nil
        }
        return true
    }

    private func applyHistoryPage(_ page: CoordinatorChatHistoryPage, requestId: String?) {
        if let requestId, supersededHistoryFetchRequestIds.remove(requestId) != nil {
            return
        }
        let matchedPending: PendingHistoryFetch?
        if let requestId {
            if let pending = pendingHistoryFetch {
                guard pending.requestId == requestId else { return }
                matchedPending = pending
                pendingHistoryFetch = nil
            } else {
                // Unsolicited or direct test injection with an explicit id.
                matchedPending = nil
            }
        } else {
            matchedPending = pendingHistoryFetch
            pendingHistoryFetch = nil
        }

        if let pending = matchedPending, pending.productId != historyProductId {
            isLoadingOlderHistory = false
            return
        }
        if let pending = matchedPending, let pageThread = pending.threadId, pageThread != activeFilterThreadID {
            isLoadingOlderHistory = false
            return
        }

        isLoadingOlderHistory = false
        historyLoadError = nil

        defer { resumeDeferredHistoryRefresh() }

        let previousTimeline = timelineEntries
        let hadEntriesBefore = !previousTimeline.isEmpty
        let firstEntryIdBefore = previousTimeline.first?.id
        let applyingToFilter = matchedPending?.threadId != nil
            || (matchedPending == nil && activeFilterThreadID != nil)

        var updatedDividers = sessionDividersById
        for divider in page.sessionDividers {
            updatedDividers[divider.sessionId] = divider
            syntheticSessionDividerIds.remove(divider.sessionId)
            if let gen = divider.generationId { refreshedDividerGenerations.insert(gen) }
        }
        sessionDividersById = updatedDividers

        // Assign tie-breaker order for newly seen sessions in older pages so
        // earlier pages sort before later ones even if timestamps tie.
        let pagesBackward = matchedPending?.kind == .olderPage
            || (matchedPending?.kind == .refreshLatest && matchedPending?.beforeCursor != nil)
        if pagesBackward {
            let newSessionIds = page.items.map(\.sessionId).reversed()
            for sessionId in newSessionIds where sessionOrderById[sessionId] == nil {
                sessionOrderById[sessionId] = nextBackwardSessionOrder
                nextBackwardSessionOrder -= 1
            }
        } else {
            for item in page.items where sessionOrderById[item.sessionId] == nil {
                sessionOrderById[item.sessionId] = nextForwardSessionOrder
                nextForwardSessionOrder += 1
            }
        }

        if applyingToFilter {
            applyFilteredHistoryStore(page: page, matchedPending: matchedPending)
        } else {
            applyUnfilteredHistoryStore(page: page, matchedPending: matchedPending)
        }

        let updatedTimeline = timelineEntries
        if applyingToFilter || activeFilterThreadID == nil {
            if !hadEntriesBefore && !updatedTimeline.isEmpty {
                CoordinatorChatFollowState.emitTrace("CHAT_MODEL historyPage initialFill entries=\(updatedTimeline.count)")
                bumpScrollVersion(reason: "historyInitialFill")
            } else if hadEntriesBefore,
                      let afterFirst = updatedTimeline.first?.id,
                      afterFirst != firstEntryIdBefore
            {
                historyPrependVersion &+= 1
                CoordinatorChatFollowState.emitTrace("CHAT_MODEL historyPage prepend version=\(historyPrependVersion) firstBefore=\(firstEntryIdBefore ?? "nil") firstAfter=\(afterFirst) countBefore=\(previousTimeline.count) countAfter=\(updatedTimeline.count)")
            } else {
                CoordinatorChatFollowState.emitTrace("CHAT_MODEL historyPage noPrepend kind=\(String(describing: matchedPending?.kind)) countBefore=\(previousTimeline.count) countAfter=\(updatedTimeline.count)")
            }
        }

        if applyingToFilter {
            markSeenIfViewingFilteredThread()
        } else if seekingFullChatEntryID != nil {
            continueSeekingFullChatEntryIfNeeded()
            if seekingFullChatEntryID != nil { return }
        }

        // An older page can consist solely of rows the live transcript already
        // renders. Keep paging so the user is not left clicking a control that
        // appears to do nothing.
        let kind = matchedPending?.kind
        let hopCursor = applyingToFilter ? filteredHistoryNextCursor : historyNextCursor
        if kind != .refreshLatest,
           updatedTimeline.count == previousTimeline.count,
           let cursor = hopCursor,
           emptyHistoryPageHops < Self.maxEmptyHistoryPageHops
        {
            emptyHistoryPageHops += 1
            if sendHistoryFetch(kind: .olderPage, beforeCursor: cursor, limit: historyPageSize) {
                return
            }
        }
        emptyHistoryPageHops = 0
    }

    private func applyUnfilteredHistoryStore(
        page: CoordinatorChatHistoryPage,
        matchedPending: PendingHistoryFetch?
    ) {
        let knownKeys = Set(historyItems.map(Self.historyKey))
        let overlapsKnownHistory = page.items.contains { knownKeys.contains(Self.historyKey($0)) }
        let hadCompletedInitialHistory = hasCompletedInitialHistoryFetch
        if !page.items.isEmpty {
            historyItems = Self.mergeHistoricalItems(existing: historyItems, incoming: page.items)
        }

        switch matchedPending?.kind {
        case .initial, nil:
            hasCompletedInitialHistoryFetch = true
            historyNextCursor = page.nextCursor
        case .olderPage:
            hasCompletedInitialHistoryFetch = true
            if let cursor = page.nextCursor, cursor != matchedPending?.beforeCursor {
                historyNextCursor = cursor
            } else {
                historyNextCursor = nil
            }
        case .refreshLatest:
            if !hadCompletedInitialHistory {
                hasCompletedInitialHistoryFetch = true
                historyNextCursor = page.nextCursor
                refreshGapHops = 0
            } else if !overlapsKnownHistory, !page.items.isEmpty, let cursor = page.nextCursor {
                var chained = false
                if refreshGapHops < Self.maxRefreshGapHops {
                    refreshGapHops += 1
                    chained = sendHistoryFetch(kind: .refreshLatest, beforeCursor: cursor, limit: historyPageSize)
                }
                if !chained {
                    refreshGapHops = 0
                    historyNextCursor = cursor
                }
            } else {
                refreshGapHops = 0
            }
        }
    }

    private func applyFilteredHistoryStore(
        page: CoordinatorChatHistoryPage,
        matchedPending: PendingHistoryFetch?
    ) {
        let knownKeys = Set(filteredHistoryItems.map(Self.historyKey))
        let overlapsKnownHistory = page.items.contains { knownKeys.contains(Self.historyKey($0)) }
        let hadCompletedInitialHistory = hasCompletedInitialFilteredHistoryFetch
        if !page.items.isEmpty {
            filteredHistoryItems = Self.mergeHistoricalItems(
                existing: filteredHistoryItems, incoming: page.items
            )
        }
        switch matchedPending?.kind {
        case .initial, nil:
            hasCompletedInitialFilteredHistoryFetch = true
            filteredHistoryNextCursor = page.nextCursor
        case .olderPage:
            hasCompletedInitialFilteredHistoryFetch = true
            if let cursor = page.nextCursor, cursor != matchedPending?.beforeCursor {
                filteredHistoryNextCursor = cursor
            } else {
                filteredHistoryNextCursor = nil
            }
        case .refreshLatest:
            if !hadCompletedInitialHistory {
                hasCompletedInitialFilteredHistoryFetch = true
                filteredHistoryNextCursor = page.nextCursor
                refreshGapHops = 0
            } else if !overlapsKnownHistory, !page.items.isEmpty, let cursor = page.nextCursor {
                var chained = false
                if refreshGapHops < Self.maxRefreshGapHops {
                    refreshGapHops += 1
                    chained = sendHistoryFetch(kind: .refreshLatest, beforeCursor: cursor, limit: historyPageSize)
                }
                if !chained {
                    refreshGapHops = 0
                    filteredHistoryNextCursor = cursor
                }
            } else {
                refreshGapHops = 0
            }
        }
    }

    private func archiveCurrentLiveGenerationBeforeRollover(into newGeneration: String) {
        guard let oldGeneration = generation, !oldGeneration.isEmpty, oldGeneration != newGeneration else {
            return
        }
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
            historyItems = Self.mergeHistoricalItems(existing: historyItems, incoming: archived)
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
                    filteredHistoryItems = Self.mergeHistoricalItems(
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

    private func updateSyntheticLiveDividerDriverIfNeeded(forGeneration gen: String, state: CoordinatorChatConnectionState) {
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

    private func resolvedLiveSessionDivider(sessionId: String) -> CoordinatorChatSessionDivider {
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

    private static func inferredDriver(from state: CoordinatorChatConnectionState) -> String {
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
        sendsAcceptedSinceFetchRequest.removeAll()
        statePushedSinceFetchRequest = false
        if afterSeq == 0 && items.isEmpty {
            isLoadingBacklog = true
        }
        if let reqId = fetch(afterSeq) {
            pendingFetchRequestId = reqId
        }
    }

    private func resetForNewGeneration(_ newGeneration: String) {
        archiveCurrentLiveGenerationBeforeRollover(into: newGeneration)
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
        requestLatestHistoryRefresh(forGeneration: newGeneration)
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
        if connectionState != state { connectionState = state }
        updateSyntheticLiveDividerDriverIfNeeded(forGeneration: generation ?? eventGeneration, state: state)
        if pendingFetchRequestId != nil { statePushedSinceFetchRequest = true }
        if let reason = state.phase.failedReason {
            if failureReason != reason { failureReason = reason }
            if isSwitchingToTerminal { isSwitchingToTerminal = false }
            if isRecoveringDriverFailure { isRecoveringDriverFailure = false }
            pendingSwitchRequestId = nil
            clearStreaming()
        } else {
            if failureReason != nil { failureReason = nil }
            if isRecoveringDriverFailure { isRecoveringDriverFailure = false }
            if !eventGeneration.isEmpty, !isBackendActive {
                isBackendActive = true
                requestFetch(afterSeq: 0)
            }
        }
    }

    private func applyItem(_ item: CoordinatorChatItem) {
        let previousTailID = transcriptTailID
        let isNew = !items.contains(where: { $0.id == item.id })
        var updated = items
        var affectsAgents = item.agent != nil || item.owningAgentId != nil
        if let existingIndex = updated.firstIndex(where: { $0.id == item.id }) {
            let existing = updated[existingIndex]
            guard item.updatedSeq >= existing.updatedSeq else { return }
            affectsAgents = affectsAgents || existing.agent != nil || existing.owningAgentId != nil
            updated[existingIndex] = item
        } else {
            let appendsInOrder = updated.last.map { Self.itemOrder($0, item) } ?? true
            updated.append(item)
            if !appendsInOrder {
                updated.sort(by: Self.itemOrder)
            }
        }
        if items != updated {
            // Bulk replacements still synchronize; a single unrelated update
            // cannot change any cached agent or its ownership descendants.
            updatingUnownedItem = !affectsAgents
            items = updated
            updatingUnownedItem = false
        }
        if item.updatedSeq > lastSeq { lastSeq = item.updatedSeq }
        noteOptimisticFilterTag(for: item)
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
        let uid = liveItemUid(forItemId: item.id)
        let isPermission: Bool
        if case .permissionRequest = item.kind {
            isPermission = true
        } else {
            isPermission = false
        }
        if activeFilterThreadID != nil {
            if isNew, shouldBumpScrollVersion(forItemUid: uid, isPermissionRequest: isPermission) {
                bumpScrollVersion()
                markSeenIfViewingFilteredThread()
            }
        } else if transcriptTailID != previousTailID {
            bumpScrollVersion()
        }

        // If the live generation rolled over before WorkDb persisted its
        // session provenance row, refresh divider metadata once the first item
        // lands so driver, start_reason, and handoff_write_id populate cleanly.
        if let gen = generation,
           !gen.isEmpty,
           syntheticSessionDividerIds.contains("gen:\(gen)"),
           !refreshedDividerGenerations.contains(gen)
        {
            requestLatestHistoryRefresh(forGeneration: gen)
        }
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
        let previousVisibleLiveTail = timelineEntries.last { entry in
            if case let .item(item) = entry { return item.isLive }
            return false
        }?.id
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

        if generationChanged {
            archiveCurrentLiveGenerationBeforeRollover(into: snapshot.generation)
        }

        generation = snapshot.generation
        isBackendActive = true
        // A state pushed while this fetch was in flight is newer than the
        // snapshot's; keep it.
        let keepPushedState = statePushedSinceFetchRequest && !generationChanged
        statePushedSinceFetchRequest = false
        let newerAcceptedIds = generationChanged ? [] : sendsAcceptedSinceFetchRequest
        sendsAcceptedSinceFetchRequest.removeAll()
        if !keepPushedState {
            connectionState = snapshot.state
            failureReason = snapshot.state.phase.failedReason
        }
        updateSyntheticLiveDividerDriverIfNeeded(forGeneration: snapshot.generation, state: connectionState)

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
        if let queue = snapshot.messageQueue {
            messageWithdrawals.applyQueue(queue, generation: snapshot.generation, preservingAccepted: newerAcceptedIds)
            for id in queue.withdrawnClientMessageIds {
                if let message = sendLedger.message(clientMessageId: id),
                   message.generation == nil || message.generation == snapshot.generation,
                   let removed = sendLedger.remove(clientMessageId: id) {
                    CoordinatorChatImageStaging.removeIfStaged(removed.attachments)
                }
            }
            publishOutgoing()
        } else {
            messageWithdrawals.enabled = false
            publishOutgoing()
        }
        let reconnecting = awaitingPostReconnectFetch
        awaitingPostReconnectFetch = false
        if reconnecting && !generationChanged {
            messageWithdrawals.reconcile(messages: sendLedger.messages, generation: snapshot.generation, send: transmitWithdrawal)
            publishOutgoing()
        }
        if generationChanged {
            pendingStopRecovery = nil
            reconcileOutgoingAcrossGenerationChange(newGeneration: snapshot.generation)
            requestLatestHistoryRefresh(forGeneration: snapshot.generation)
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
        if activeFilterThreadID != nil {
            let visibleTail = timelineEntries.last { entry in
                if case let .item(item) = entry { return item.isLive }
                return false
            }?.id
            if visibleTail != previousVisibleLiveTail {
                bumpScrollVersion()
            }
        } else if transcriptTailID != previousTailID {
            bumpScrollVersion()
        }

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
                let uid = liveItemUid(forItemId: streamingDisplay!.itemId)
                streamingDisplay = nil
                if shouldBumpScrollVersion(forItemUid: uid) {
                    bumpScrollVersion()
                }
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
            let uid = liveItemUid(forItemId: next.itemId)
            if shouldBumpScrollVersion(forItemUid: uid) || visibleStreamingDisplay != nil {
                bumpScrollVersion()
            }
        }
    }

    private func clearStreaming() {
        streamingFlushTask?.cancel()
        streamingFlushTask = nil
        let clearedUid = streamingDisplay.map { liveItemUid(forItemId: $0.itemId) }
        let wasVisible = visibleStreamingDisplay != nil
        rawStreaming = nil
        lastStreamingPublishAt = nil
        if streamingDisplay != nil {
            streamingDisplay = nil
            if wasVisible || (clearedUid.map { shouldBumpScrollVersion(forItemUid: $0) } ?? false) {
                bumpScrollVersion()
            }
        }
    }

    func bumpScrollVersion(reason: StaticString = #function) {
        scrollVersion &+= 1
        CoordinatorChatFollowState.emitTrace("CHAT_MODEL bumpScrollVersion=\(scrollVersion) reason=\(reason)")
    }

    func invalidateTimelineProjectionCaches() {
        cachedTranscriptItems = nil
        cachedTimelineEntries = nil
        cachedHistoricalSessionItems = nil
        cachedHistoricalKnownAgentsBySession = nil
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

    private static func cleanHistoryError(_ message: String) -> String {
        let prefix = "coordinator_chat:"
        let trimmed: String
        if message.hasPrefix(prefix) {
            trimmed = String(message.dropFirst(prefix.count)).trimmingCharacters(in: .whitespacesAndNewlines)
        } else {
            trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return trimmed.isEmpty ? "Could not load earlier coordinator messages." : trimmed
    }

    // MARK: - Cross-Session Timeline Projection

    private func historicalItemsBySession() -> [String: [CoordinatorChatItem]] {
        if let cachedHistoricalSessionItems { return cachedHistoricalSessionItems }
        var map: [String: [CoordinatorChatItem]] = [:]
        for entry in displayedHistoryItems {
            map[entry.sessionId, default: []].append(entry.item)
        }
        cachedHistoricalSessionItems = map
        return map
    }

    private func historicalKnownAgents(forSession sessionId: String) -> [String: CoordinatorChatAgentItem] {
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

    private func buildTimelineEntries() -> [CoordinatorChatTimelineEntry] {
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

    private func compareSessions(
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

    private func sessionSortTimestamp(_ sessionId: String, items: [CoordinatorChatHistoricalItem]) -> UInt64 {
        let dividerStart = sessionDividersById[sessionId]?.startedAtMs ?? 0
        if dividerStart > 0 { return dividerStart }
        return items.map(\.createdAtMs).filter { $0 > 0 }.min() ?? 0
    }

    private static func historicalItemOrder(
        _ lhs: CoordinatorChatHistoricalItem,
        _ rhs: CoordinatorChatHistoricalItem
    ) -> Bool {
        if lhs.itemSeq != rhs.itemSeq { return lhs.itemSeq < rhs.itemSeq }
        if lhs.createdAtMs != rhs.createdAtMs { return lhs.createdAtMs < rhs.createdAtMs }
        return lhs.itemUid < rhs.itemUid
    }

    private static func mergeHistoricalItems(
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

    private static func deduplicatedHistorical(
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
