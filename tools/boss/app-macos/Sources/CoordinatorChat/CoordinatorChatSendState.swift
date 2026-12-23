import Foundation

// MARK: - Outgoing Message State

/// Where one operator message the app sent stands before the engine's
/// conversation shows it as delivered.
///
/// The wire carries no per-message queue flag. A message is `pending` from the
/// moment the composer sends it until the engine acknowledges the send,
/// `queued` once the engine has written it to its intent log but the
/// conversation has not yet echoed it, and gone from this ledger once an
/// operator message item with the same client message id arrives (the
/// delivered state, rendered by the conversation itself). `failed` retains
/// the text for Retry or Edit.
enum CoordinatorChatSendStatus: Equatable, Sendable {
    case pending
    case queued
    case failed(reason: String)

    var isFailed: Bool {
        if case .failed = self { return true }
        return false
    }
}

/// One message in flight, shown inline after the conversation items.
struct CoordinatorChatOutgoingMessage: Identifiable, Equatable, Sendable {
    let clientMessageId: String
    let text: String
    var status: CoordinatorChatSendStatus
    /// Conversation generation this send targeted, when known.
    var withdrawal: CoordinatorChatWithdrawalState? = nil
    var cancellationAllowed = false
    var generation: String? = nil
    var attachments: [CoordinatorChatDraftAttachment] = []
    /// Thread the composer was filtering to when this send left, if any.
    var threadId: String? = nil

    var id: String { clientMessageId }
}

/// Ordered record of messages sent from this app process that the engine's
/// conversation has not echoed yet. Pure value type: the model owns one and
/// tests drive it directly.
struct CoordinatorChatSendLedger: Equatable, Sendable {
    private(set) var messages: [CoordinatorChatOutgoingMessage] = []
    /// Engine request id carrying each client message id's send, so a refusal
    /// or error that names only the request can be attributed to its message.
    private var clientMessageIdByRequestId: [String: String] = [:]

    var isEmpty: Bool { messages.isEmpty }

    /// Sends the engine has accepted but not yet echoed into the conversation.
    var queuedMessages: [CoordinatorChatOutgoingMessage] {
        messages.filter { $0.status == .queued }
    }

    /// Count of sends the engine has accepted but not yet echoed.
    var queuedCount: Int {
        queuedMessages.count
    }

    /// Pending messages that have no in-flight send request (for example after
    /// a connection drop cleared request attribution).
    var untransmittedPendingMessages: [CoordinatorChatOutgoingMessage] {
        let inFlight = Set(clientMessageIdByRequestId.values)
        return messages.filter { $0.status == .pending && !inFlight.contains($0.clientMessageId) }
    }

    func message(clientMessageId: String) -> CoordinatorChatOutgoingMessage? {
        messages.first { $0.clientMessageId == clientMessageId }
    }

    /// Adds a message as `pending`, or returns it to `pending` when the same
    /// client message id is resent (the engine treats the id as an
    /// idempotency key, so a resend never duplicates the prompt).
    mutating func beginSend(
        clientMessageId: String,
        text: String,
        attachments: [CoordinatorChatDraftAttachment] = [],
        generation: String? = nil,
        threadId: String? = nil
    ) {
        if let index = messages.firstIndex(where: { $0.clientMessageId == clientMessageId }) {
            messages[index].status = .pending
            messages[index].generation = generation
            if !attachments.isEmpty {
                messages[index].attachments = attachments
            }
            if threadId != nil {
                messages[index].threadId = threadId
            }
        } else {
            messages.append(CoordinatorChatOutgoingMessage(
                clientMessageId: clientMessageId,
                text: text,
                status: .pending,
                generation: generation,
                attachments: attachments,
                threadId: threadId
            ))
        }
    }

    /// Re-files messages sent under a thread that was merged into another.
    mutating func retarget(_ mergedIds: [String: String]) {
        for index in messages.indices {
            if let survivor = messages[index].threadId.flatMap({ mergedIds[$0] }) {
                messages[index].threadId = survivor
            }
        }
    }

    mutating func bind(requestId: String, to clientMessageId: String) {
        clientMessageIdByRequestId[requestId] = clientMessageId
    }

    /// The engine acknowledged the send. Does not override a failure that was
    /// recorded for the same message in the meantime.
    mutating func markAccepted(clientMessageId: String) {
        guard let index = messages.firstIndex(where: { $0.clientMessageId == clientMessageId }),
              messages[index].status == .pending
        else { return }
        messages[index].status = .queued
    }

    /// Records a failure for the send carried by `requestId`. Returns whether
    /// the request belonged to a message in this ledger.
    @discardableResult
    mutating func markFailed(requestId: String, reason: String) -> Bool {
        guard let clientMessageId = clientMessageIdByRequestId.removeValue(forKey: requestId) else {
            return false
        }
        markFailed(clientMessageId: clientMessageId, reason: reason)
        return true
    }

    mutating func markFailed(clientMessageId: String, reason: String) {
        guard let index = messages.firstIndex(where: { $0.clientMessageId == clientMessageId }) else { return }
        messages[index].status = .failed(reason: reason)
    }

    /// Fails every message that has not been delivered and has not already
    /// failed, for events that end the conversation they were sent into.
    /// When `exceptGeneration` is provided, messages already belonging to that
    /// generation (or actively in flight without a prior generation) are kept.
    mutating func failUndelivered(reason: String, exceptGeneration: String? = nil) {
        let inFlight = Set(clientMessageIdByRequestId.values)
        var failedIds = Set<String>()
        for index in messages.indices where !messages[index].status.isFailed {
            if let exceptGeneration {
                if messages[index].generation == exceptGeneration {
                    continue
                }
                if messages[index].generation == nil, inFlight.contains(messages[index].clientMessageId) {
                    messages[index].generation = exceptGeneration
                    continue
                }
            }
            messages[index].status = .failed(reason: reason)
            failedIds.insert(messages[index].clientMessageId)
        }
        if !failedIds.isEmpty {
            clientMessageIdByRequestId = clientMessageIdByRequestId.filter { !failedIds.contains($0.value) }
        }
    }

    /// Drops request attribution after the connection that carried the
    /// requests is gone: their answers can no longer arrive.
    mutating func forgetRequests() {
        clientMessageIdByRequestId.removeAll()
    }

    @discardableResult
    mutating func remove(clientMessageId: String) -> CoordinatorChatOutgoingMessage? {
        guard let index = messages.firstIndex(where: { $0.clientMessageId == clientMessageId }) else { return nil }
        clientMessageIdByRequestId = clientMessageIdByRequestId.filter { $0.value != clientMessageId }
        return messages.remove(at: index)
    }

    /// Removes the queued message a Stop returned to the composer. The engine
    /// names the message by client id; a draft without one is matched by its
    /// exact text against the oldest queued message.
    @discardableResult
    mutating func removeReturned(_ draft: CoordinatorChatReturnedDraft) -> CoordinatorChatOutgoingMessage? {
        if let id = draft.clientMessageId, let removed = remove(clientMessageId: id) {
            return removed
        }
        if let match = messages.first(where: { $0.status == .queued && $0.text == draft.text }) {
            return remove(clientMessageId: match.clientMessageId)
        }
        return nil
    }

    /// Removes every message the conversation now shows as an operator
    /// message. Returns whether anything was removed.
    @discardableResult
    mutating func removeDelivered(clientMessageIds: Set<String>) -> Bool {
        guard !messages.isEmpty, !clientMessageIds.isEmpty else { return false }
        let delivered = messages.filter { clientMessageIds.contains($0.clientMessageId) }
        for message in delivered {
            remove(clientMessageId: message.clientMessageId)
        }
        return !delivered.isEmpty
    }
}

// MARK: - Composer Commands

/// What a command the text view reports means for the composer.
enum CoordinatorChatComposerCommand: Equatable, Sendable {
    /// Return: send the draft.
    case send
    /// Shift-Return (or Option-/Control-Return): a newline in the draft.
    case insertNewline
    /// Escape: stop the turn.
    case stop
    /// Anything else: the text view handles it.
    case passthrough

    /// Maps the AppKit editing command selector name and the modifier keys held
    /// when it fired. Text-view commands are never delivered while an input
    /// method holds marked text, so composing text with Return never sends.
    static func resolve(selectorName: String, shift: Bool, option: Bool, control: Bool) -> Self {
        switch selectorName {
        case "insertNewline:":
            return shift || option || control ? .insertNewline : .send
        case "insertNewlineIgnoringFieldEditor:", "insertLineBreak:":
            return .insertNewline
        case "cancelOperation:":
            return .stop
        default:
            return .passthrough
        }
    }
}
