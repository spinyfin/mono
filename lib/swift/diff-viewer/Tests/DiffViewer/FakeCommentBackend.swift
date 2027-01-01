import DiffCommenting
import DiffModel
import Foundation

struct FakeCommentError: LocalizedError {
    let text: String
    var errorDescription: String? { text }
}

/// A commenting backend held in memory. It can be made slow (`gate`), made to
/// fail (`failure`), and told to publish text a piece at a time.
@MainActor
final class FakeCommentBackend: DiffCommentBackend {
    static let note = DiffCommentAction(
        id: "note", title: "Note", symbol: "note.text", placeholder: "Leave a note")
    static let suggest = DiffCommentAction(
        id: "suggest", title: "Suggest", symbol: "pencil", placeholder: "Why change it?",
        collects: .messageAndEditedLines)

    var actionsFor: (DiffCommentPlace) -> [DiffCommentAction] = { _ in [note, suggest] }
    var supported: DiffCommentOperations = []
    /// Every call waits here before it finishes.
    var gate: AsyncGate?
    /// Every call fails with this while it is set.
    var failure: FakeCommentError?

    private(set) var list: [DiffConversation] = []
    private(set) var submissions: [DiffCommentSubmission] = []
    private(set) var replies: [String] = []
    private(set) var subscriptions = 0
    /// Subscriptions whose reader has stopped listening.
    private(set) var endedSubscriptions = 0
    private var continuations: [AsyncStream<[DiffConversation]>.Continuation] = []
    private var nextID = 1

    func actions(for place: DiffCommentPlace) -> [DiffCommentAction] { actionsFor(place) }

    func conversations() -> AsyncStream<[DiffConversation]> {
        let (stream, continuation) = AsyncStream.makeStream(of: [DiffConversation].self)
        subscriptions += 1
        continuations.append(continuation)
        continuation.onTermination = { [weak self] _ in
            Task { @MainActor in self?.endedSubscriptions += 1 }
        }
        continuation.yield(list)
        return stream
    }

    func publish(_ list: [DiffConversation]) {
        self.list = list
        for continuation in continuations { continuation.yield(list) }
    }

    func message(_ text: String, author: String = "Ada", editedLines: String? = nil,
                 streaming: Bool = false) -> DiffCommentMessage {
        defer { nextID += 1 }
        return DiffCommentMessage(id: "m\(nextID)", author: author, date: Date(timeIntervalSince1970: 86_400),
                                  markdown: text, editedLines: editedLines, isStreaming: streaming)
    }

    /// Replaces the text of the last message of a conversation, as an answer
    /// that is still being written does.
    func stream(_ text: String, into id: String, finished: Bool = false) {
        publish(list.map { conversation in
            guard conversation.id == id, let last = conversation.messages.last else { return conversation }
            let grown = DiffCommentMessage(id: last.id, author: last.author, date: last.date, markdown: text,
                                           editedLines: last.editedLines, isStreaming: !finished)
            return DiffConversation(id: conversation.id, place: conversation.place,
                                    messages: conversation.messages.dropLast() + [grown],
                                    state: conversation.state, isResolved: conversation.isResolved)
        })
    }

    private func change(_ id: String, _ body: (DiffConversation) -> DiffConversation?) {
        publish(list.compactMap { $0.id == id ? body($0) : $0 })
    }

    private func finish() async throws {
        if let gate { await gate.wait() }
        if let failure { throw failure }
    }

    func submit(_ submission: DiffCommentSubmission) async throws {
        submissions.append(submission)
        try await finish()
        let first = message(submission.message, author: "You", editedLines: submission.editedLines)
        publish(list + [DiffConversation(
            id: "c\(first.id)", place: submission.place, messages: [first],
            state: DiffConversationState(label: submission.action.title, symbol: submission.action.symbol))])
    }

    func reply(_ text: String, to conversation: DiffConversation.ID) async throws {
        replies.append(text)
        try await finish()
        let reply = message(text, author: "You")
        change(conversation) {
            DiffConversation(id: $0.id, place: $0.place, messages: $0.messages + [reply],
                             state: $0.state, isResolved: $0.isResolved)
        }
    }

    func operations(for conversation: DiffConversation, message: DiffCommentMessage?) -> DiffCommentOperations {
        supported
    }

    func edit(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID,
              to text: String) async throws {
        guard supported.contains(.edit) else { throw DiffCommentError.unsupported }
        try await finish()
        change(conversation) { old in
            DiffConversation(id: old.id, place: old.place, messages: old.messages.map {
                $0.id == message
                    ? DiffCommentMessage(id: $0.id, author: $0.author, date: $0.date, markdown: text,
                                         editedLines: $0.editedLines)
                    : $0
            }, state: old.state, isResolved: old.isResolved)
        }
    }

    func delete(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID) async throws {
        guard supported.contains(.delete) else { throw DiffCommentError.unsupported }
        try await finish()
        change(conversation) { old in
            let kept = old.messages.filter { $0.id != message }
            return kept.isEmpty ? nil : DiffConversation(
                id: old.id, place: old.place, messages: kept, state: old.state, isResolved: old.isResolved)
        }
    }

    func setResolved(_ resolved: Bool, conversation: DiffConversation.ID) async throws {
        guard supported.contains(.resolve) else { throw DiffCommentError.unsupported }
        try await finish()
        change(conversation) {
            DiffConversation(
                id: $0.id, place: $0.place, messages: $0.messages,
                state: resolved ? DiffConversationState(label: "Done", symbol: "checkmark", tone: .positive) : nil,
                isResolved: resolved)
        }
    }
}
