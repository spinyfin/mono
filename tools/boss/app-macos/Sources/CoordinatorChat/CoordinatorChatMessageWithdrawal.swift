import Foundation

enum CoordinatorChatWithdrawalStatus: String, Sendable {
    case withdrawn
    case alreadyDispatched = "already_dispatched"
    case notFound = "not_found"
}

enum CoordinatorChatWithdrawalState: Equatable, Sendable {
    case pending
    case failed(String)
    case deliveryStarted
}

/// Keeps cancellation intent separate from sending and Stop. A lost answer is
/// retried by identity against the engine; it never becomes a new send.
struct CoordinatorChatMessageWithdrawals {
    struct Entry {
        let generation: String
        var state: CoordinatorChatWithdrawalState
        var requestId: String?
    }

    var enabled = false
    private var knownQueued: Set<String>?
    private(set) var entries: [String: Entry] = [:]

    mutating func begin(
        message: CoordinatorChatOutgoingMessage,
        generation: String,
        send: (String, String) -> String?
    ) {
        guard enabled, knownQueued?.contains(message.id) != false, message.status == .queued, entries[message.id]?.requestId == nil,
              entries[message.id]?.state != .deliveryStarted else { return }
        let requestId = send(generation, message.id)
        entries[message.id] = Entry(
            generation: generation,
            state: requestId == nil ? .failed("Not connected. Retry cancellation after reconnecting.") : .pending,
            requestId: requestId
        )
    }

    mutating func markAccepted(clientMessageId: String) {
        knownQueued?.insert(clientMessageId)
    }

    mutating func connectionLost() {
        for id in entries.keys {
            entries[id]?.requestId = nil
            entries[id]?.state = .failed("Checking cancellation after reconnecting…")
        }
    }

    mutating func reconcile(
        messages: [CoordinatorChatOutgoingMessage], generation: String,
        send: (String, String) -> String?
    ) {
        for message in messages where entries[message.id]?.generation == generation {
            begin(message: message, generation: generation, send: send)
        }
    }

    mutating func applyQueue(
        _ queue: CoordinatorChatMessageQueue, generation: String, preservingAccepted: Set<String> = []
    ) {
        enabled = queue.withdrawalEnabled
        // A send accepted after the fetch began is newer than its queue snapshot.
        let queued = Set(queue.queuedClientMessageIds).union(preservingAccepted)
        knownQueued = queued
        for (id, entry) in entries where entry.generation == generation && entry.requestId == nil {
            if queued.contains(id), !enabled {
                entries[id] = nil
            } else if queued.contains(id), entry.state == .deliveryStarted {
                entries[id]?.state = .failed("The message is still queued. Retry cancellation.")
            } else if !queued.contains(id) {
                entries[id]?.state = .deliveryStarted
            }
        }
    }

    mutating func fail(requestId: String?, reason: String) -> Bool {
        guard let requestId, let id = entries.first(where: { $0.value.requestId == requestId })?.key else { return false }
        entries[id]?.requestId = nil
        entries[id]?.state = .failed(reason)
        return true
    }

    /// Returns true only for confirmed withdrawal matching our exact request.
    mutating func apply(
        generation: String, id: String, status: CoordinatorChatWithdrawalStatus, requestId: String?
    ) -> Bool {
        guard let requestId, let entry = entries[id],
              entry.generation == generation, entry.requestId == requestId else { return false }
        switch status {
        case .withdrawn:
            entries[id] = nil
            return true
        case .alreadyDispatched:
            entries[id]?.state = .deliveryStarted
        case .notFound:
            entries[id]?.state = .failed("This message is no longer queued. Refreshing its delivery status…")
        }
        entries[id]?.requestId = nil
        return false
    }

    mutating func decorate(_ messages: [CoordinatorChatOutgoingMessage]) -> [CoordinatorChatOutgoingMessage] {
        let ids = Set(messages.map(\.id))
        entries = entries.filter { ids.contains($0.key) }
        return messages.map { message in
            var message = message
            message.withdrawal = entries[message.id]?.state
            message.cancellationAllowed = enabled && knownQueued?.contains(message.id) != false
            return message
        }
    }
}
