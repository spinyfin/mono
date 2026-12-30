import Foundation
import Observation

/// What a worker conversation pane asks of the engine.
struct WorkerConversationTransport {
    var subscribe: @MainActor ([String]) -> Void = { _ in }
    var unsubscribe: @MainActor ([String]) -> Void = { _ in }
    // Each of these returns the request id its reply will carry, or nil when
    // nothing was sent.
    var requestPage: @MainActor (_ runId: String, _ beforeSeq: UInt64?) -> String? = { _, _ in nil }
    var send: @MainActor (_ runId: String, _ text: String) -> String? = { _, _ in nil }
    var interrupt: @MainActor (_ runId: String) -> String? = { _ in nil }
}

/// One transcript row: a root item plus the subagent items nested under it.
struct WorkerConversationRow: Identifiable, Equatable, Sendable {
    let item: CoordinatorChatItem
    var agentItems: [CoordinatorChatItem] = []
    /// The worker's opening instructions, shown collapsed.
    var isBrief = false
    /// Set when this row stands for a folded run of calls; `item` is then the
    /// member whose id the run took.
    var toolRun: CoordinatorChatToolRun? = nil

    var id: String { item.id }
}

enum WorkerConversationLoadPhase: Equatable, Sendable {
    case loading
    case loaded
    case failed(reason: String)
}

enum WorkerConversationSendStatus: Equatable, Sendable {
    case idle
    case sending
    /// The engine holds the message until the worker can take it.
    case queued
    case failed(reason: String)
}

enum WorkerConversationInterruptStatus: Equatable, Sendable {
    case idle
    case requested
    case sent
    case failed(reason: String)
}

/// One worker run's conversation: what the engine's feed said, shaped into the
/// rows the coordinator chat views draw, plus the pane's composer state. Held
/// by `WorkerConversationStore`, so it outlives any one pane showing it.
@MainActor
@Observable
final class WorkerConversationModel {
    nonisolated static let pageSize = 200
    /// Rows handed to the view at first; scrolling to the top reveals more.
    static let renderWindowStep = 100
    /// Items kept while the reader follows the tail. Older ones are asked for
    /// again if they scroll back.
    static let retainedItemLimit = 2000

    private struct SentMessage {
        let requestId: String
        let text: String
        let afterSeq: UInt64
        /// Given back to the composer because the run ended with it queued.
        var givenBack = false
    }

    let runId: String

    private(set) var rows: [WorkerConversationRow] = []
    private(set) var streaming: CoordinatorChatStreamingDisplay?
    private(set) var state: CoordinatorChatConnectionState = .initial
    private(set) var runStatus: String?
    private(set) var hasOlder = false
    private(set) var loadPhase: WorkerConversationLoadPhase = .loading
    private(set) var isLoadingOlder = false
    private(set) var contentVersion: UInt64 = 0
    private(set) var sendVersion: UInt64 = 0
    private(set) var historyPrependVersion: UInt64 = 0
    private(set) var renderLimit = WorkerConversationModel.renderWindowStep
    var draft = ""
    /// What the reader has opened in tool runs.
    @ObservationIgnored let toolRunExpansion = CoordinatorChatToolRunExpansion()
    private(set) var sendStatus: WorkerConversationSendStatus = .idle
    private(set) var interruptStatus: WorkerConversationInterruptStatus = .idle

    @ObservationIgnored var transport: WorkerConversationTransport
    @ObservationIgnored private let loadTimeout: Duration
    @ObservationIgnored private var itemsById: [String: CoordinatorChatItem] = [:]
    @ObservationIgnored private var inProgress: CoordinatorChatInProgressMessage?
    @ObservationIgnored private var pageRequest: String?
    @ObservationIgnored private var olderRequest: String?
    @ObservationIgnored private var sentMessage: SentMessage?
    /// Whether any history page has arrived. Until one has, pushed items are
    /// only the tail of the conversation.
    @ObservationIgnored private var hasLandedPage = false
    @ObservationIgnored private var interruptRequest: String?
    /// Items pushed while a history page was on its way; the page was read
    /// before them.
    @ObservationIgnored private var pushedSinceRequest: [CoordinatorChatItem]?
    @ObservationIgnored private var timeoutTask: Task<Void, Never>?
    @ObservationIgnored private var isViewportFollowing = true
    /// Keeps each run's row id stable as calls join it.
    @ObservationIgnored private var toolRunIDs: [String: String] = [:]

    init(runId: String, transport: WorkerConversationTransport, loadTimeout: Duration = .seconds(15)) {
        self.runId = runId
        self.transport = transport
        self.loadTimeout = loadTimeout
    }

    var visibleRows: ArraySlice<WorkerConversationRow> { rows.suffix(renderLimit) }
    var hasContent: Bool { !rows.isEmpty || streaming != nil }

    // MARK: - Loading

    /// Fetch the latest page. What is already held stays on screen meanwhile.
    func load() {
        timeoutTask?.cancel()
        olderRequest = nil
        isLoadingOlder = false
        if loadPhase != .loaded || rows.isEmpty { loadPhase = .loading }
        pushedSinceRequest = []
        pageRequest = transport.requestPage(runId, nil)
        guard let requestId = pageRequest else {
            fail("Not connected to the engine.")
            return
        }
        timeoutTask = Task { [weak self, loadTimeout] in
            try? await Task.sleep(for: loadTimeout)
            guard !Task.isCancelled else { return }
            self?.loadTimedOut(requestId)
        }
    }

    /// The request id is kept, so a reply that arrives late still lands.
    func loadTimedOut(_ requestId: String) {
        guard pageRequest == requestId, loadPhase == .loading else { return }
        fail("The engine did not answer.")
    }

    private func fail(_ reason: String) {
        loadPhase = .failed(reason: reason)
        contentVersion &+= 1
    }

    /// Show more of the history: first the held rows the window hides, then
    /// the next page from the engine.
    func loadOlderIfNeeded() {
        if rows.count > renderLimit {
            renderLimit += Self.renderWindowStep
            historyPrependVersion &+= 1
            contentVersion &+= 1
            return
        }
        guard hasOlder, olderRequest == nil, pageRequest == nil,
              let oldest = itemsById.values.map(\.seq).min()
        else { return }
        olderRequest = transport.requestPage(runId, oldest)
        isLoadingOlder = olderRequest != nil
    }

    func receivePage(_ snapshot: WorkerConversationSnapshot, requestId: String?) {
        if let olderRequest, requestId == olderRequest {
            self.olderRequest = nil
            isLoadingOlder = false
            guard snapshot.unavailable == nil else { return }
            merge(snapshot.items)
            hasOlder = snapshot.hasOlder
            renderLimit += Self.renderWindowStep
            historyPrependVersion &+= 1
            rebuild()
            return
        }
        guard let pageRequest, requestId == pageRequest else { return }
        self.pageRequest = nil
        timeoutTask?.cancel()
        let pushed = pushedSinceRequest ?? []
        pushedSinceRequest = nil
        if let reason = snapshot.unavailable {
            runStatus = snapshot.runStatus ?? runStatus
            fail(reason)
            return
        }
        itemsById = [:]
        merge(snapshot.items)
        merge(pushed)
        hasOlder = snapshot.hasOlder
        // A push that overtook this page carries newer state than the page.
        if pushed.isEmpty || snapshot.state.lastSeq >= state.lastSeq {
            apply(snapshot)
        }
        hasLandedPage = true
        loadPhase = .loaded
        rebuild()
    }

    func receiveUpdate(_ snapshot: WorkerConversationSnapshot) {
        if let reason = snapshot.unavailable {
            runStatus = snapshot.runStatus ?? runStatus
            fail(reason)
            return
        }
        if snapshot.reset {
            // A new journal: what was held, and any page read from the old
            // one, no longer describes this run.
            itemsById = [:]
            hasOlder = false
            if pageRequest != nil { load() }
        }
        merge(snapshot.items)
        pushedSinceRequest?.append(contentsOf: snapshot.items)
        apply(snapshot)
        // With no page yet, a push must not hide the failure and its Retry.
        if hasLandedPage, pageRequest == nil { loadPhase = .loaded }
        if interruptStatus == .sent, !snapshot.items.isEmpty { interruptStatus = .idle }
        trim()
        rebuild()
    }

    private func apply(_ snapshot: WorkerConversationSnapshot) {
        state = snapshot.state
        runStatus = snapshot.runStatus ?? runStatus
        inProgress = snapshot.inProgress
    }

    private func merge(_ items: [CoordinatorChatItem]) {
        for item in items {
            if let held = itemsById[item.id], held.updatedSeq > item.updatedSeq { continue }
            itemsById[item.id] = item
            noteEcho(item)
        }
    }

    private func trim() {
        guard isViewportFollowing, itemsById.count > Self.retainedItemLimit else { return }
        let excess = itemsById.count - Self.retainedItemLimit
        for item in itemsById.values.sorted(by: { $0.seq < $1.seq }).prefix(excess) {
            itemsById[item.id] = nil
        }
        hasOlder = true
    }

    /// The reader returned to the tail, or left it.
    func noteViewportFollowing(_ following: Bool) {
        guard following != isViewportFollowing else { return }
        isViewportFollowing = following
        if following, rows.count > Self.renderWindowStep {
            renderLimit = Self.renderWindowStep
            contentVersion &+= 1
        }
    }

    private func rebuild() {
        let sorted = itemsById.values.sorted { ($0.seq, $0.id) < ($1.seq, $1.id) }
        let agentSessions = Set(sorted.compactMap { $0.agent?.sessionId })
        let display = streamingDisplay()
        var next = sorted.filter { item in
            item.id != display?.itemId && Self.isTranscriptRoot(item, agentSessions: agentSessions)
        }.map { item in
            WorkerConversationRow(
                item: item,
                agentItems: CoordinatorChatAgentItem.descendants(of: item, in: sorted)
            )
        }
        if hasLandedPage, !hasOlder, let brief = next.firstIndex(where: { Self.isEngineMessage($0.item) }) {
            next[brief].isBrief = true
        }
        next = folded(next, tailCovered: display != nil)
        if rows != next { rows = next }
        if streaming != display { streaming = display }
        contentVersion &+= 1
    }

    /// `rows` with each run of calls folded into one. Done before the render
    /// window, so the window counts rows as drawn.
    private func folded(_ rows: [WorkerConversationRow], tailCovered: Bool) -> [WorkerConversationRow] {
        // A call left unfinished by a run that has ended will never finish.
        let isLive = !WorkerConversationStatus.hasEnded(runStatus: runStatus)
        let grouped = CoordinatorChatToolRunGrouping.group(
            rows.map { .init(id: $0.id, item: $0.item, isLive: isLive) },
            tailCovered: tailCovered,
            previousRunIDs: toolRunIDs
        )
        toolRunExpansion.revealFoldedOpenMembers(in: grouped.runIDs, previousRunIDs: toolRunIDs)
        toolRunIDs = grouped.runIDs
        return grouped.rows.map { row in
            switch row {
            case let .source(index):
                return rows[index]
            case let .run(run, representative):
                var folded = rows[representative]
                folded.toolRun = run
                return folded
            }
        }
    }

    /// The message being streamed, unless its finished item is already held.
    private func streamingDisplay() -> CoordinatorChatStreamingDisplay? {
        guard let inProgress, !inProgress.text.isEmpty else { return nil }
        if let held = itemsById[inProgress.itemId], held.updatedSeq >= inProgress.updatedSeq,
           case let .message(message) = held.kind, !message.text.isEmpty {
            return nil
        }
        return CoordinatorChatStreamingDisplay(inProgress: inProgress)
    }

    private static func isTranscriptRoot(_ item: CoordinatorChatItem, agentSessions: Set<String>) -> Bool {
        if let owner = item.owningAgentId, agentSessions.contains(owner) { return false }
        switch item.kind {
        case .usage:
            return false
        case let .message(message):
            return !message.hiddenFromChat && (message.role != .coordinator || !message.text.isEmpty)
        default:
            return true
        }
    }

    private static func isEngineMessage(_ item: CoordinatorChatItem) -> Bool {
        if case let .message(message) = item.kind { return message.role == .engine }
        return false
    }

    // MARK: - Sending and interrupting

    var canSend: Bool {
        sendStatus != .sending && !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    func sendDraft() {
        let text = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard canSend else { return }
        guard let requestId = transport.send(runId, text) else {
            sendStatus = .failed(reason: "Not connected to the engine. The message was not sent.")
            return
        }
        sentMessage = SentMessage(requestId: requestId, text: text, afterSeq: state.lastSeq)
        draft = ""
        sendStatus = .sending
        sendVersion &+= 1
    }

    func receiveProbe(_ outcome: WorkerProbeOutcome, requestId: String?) {
        guard let sentMessage, requestId == sentMessage.requestId else { return }
        switch outcome {
        case .delivered:
            sendStatus = .idle
        case .queued:
            sendStatus = .queued
        case let .refused(reason):
            sendFailed(reason)
        }
    }

    private func sendFailed(_ reason: String) {
        if draft.isEmpty, let sentMessage { draft = sentMessage.text }
        sentMessage = nil
        sendStatus = .failed(reason: reason)
    }

    /// Text or a send that exists only here, so the model must be kept.
    var holdsUnsentInput: Bool {
        !draft.isEmpty || sendStatus == .sending || sendStatus == .queued
    }

    /// The run ended with the message still queued: give the text back. The
    /// message is still remembered, in case the final conversation shows that
    /// the worker did get it.
    func queuedMessageStranded() {
        guard sendStatus == .queued, let text = sentMessage?.text else { return }
        draft = draft.isEmpty ? text : "\(text)\n\n\(draft)"
        sentMessage?.givenBack = true
        sendStatus = .failed(reason: "The run ended before the worker took the message.")
    }

    /// The worker's conversation now shows the message that was sent.
    private func noteEcho(_ item: CoordinatorChatItem) {
        guard let sentMessage, item.seq > sentMessage.afterSeq,
              case let .message(message) = item.kind, message.role == .engine,
              message.text.contains(sentMessage.text)
        else { return }
        self.sentMessage = nil
        sendStatus = .idle
        if sentMessage.givenBack, draft.hasPrefix(sentMessage.text) {
            draft = String(draft.dropFirst(sentMessage.text.count).drop(while: \.isNewline))
        }
    }

    func interrupt() {
        guard interruptStatus != .requested else { return }
        interruptRequest = transport.interrupt(runId)
        interruptStatus = interruptRequest == nil
            ? .failed(reason: "Not connected to the engine. The worker was not interrupted.")
            : .requested
    }

    func receiveInterrupted() {
        guard interruptRequest != nil else { return }
        interruptRequest = nil
        interruptStatus = .sent
    }

    /// An engine error answering one of this pane's requests.
    func handleRequestError(_ message: String, requestId: String) -> Bool {
        if requestId == pageRequest {
            pageRequest = nil
            pushedSinceRequest = nil
            timeoutTask?.cancel()
            fail(message)
        } else if requestId == olderRequest {
            olderRequest = nil
            isLoadingOlder = false
        } else if requestId == sentMessage?.requestId {
            sendFailed(message)
        } else if requestId == interruptRequest {
            interruptRequest = nil
            interruptStatus = .failed(reason: message)
        } else {
            return false
        }
        return true
    }

    func connectionLost() {
        timeoutTask?.cancel()
        pageRequest = nil
        olderRequest = nil
        pushedSinceRequest = nil
        isLoadingOlder = false
        if sendStatus == .sending {
            sendFailed("The connection was lost before the engine confirmed the message.")
        }
        if interruptRequest != nil {
            interruptRequest = nil
            interruptStatus = .failed(reason: "The connection was lost before the engine confirmed the interrupt.")
        }
        fail("Lost the connection to the engine.")
    }
}
