import DiffCommenting
import DiffModel
import DiffViewer
import Foundation

/// A commenting backend that keeps everything in memory. It offers three
/// actions of its own and decides what state a conversation is in; the viewer
/// only shows them.
@MainActor
final class DemoCommentBackend: DiffCommentBackend {
    /// How an operation ends, so a capture can show it in progress or failed.
    enum Behaviour {
        case working, slow, failing
    }

    struct Failure: LocalizedError {
        var errorDescription: String? { "The notebook is read-only right now." }
    }

    static let note = DiffCommentAction(
        id: "note", title: "Note", symbol: "note.text", placeholder: "Leave a note on these lines")
    static let suggest = DiffCommentAction(
        id: "suggest", title: "Suggest", symbol: "pencil.line",
        placeholder: "Say why the lines should read this way", collects: .messageAndEditedLines)
    static let flag = DiffCommentAction(
        id: "flag", title: "Flag", symbol: "flag", placeholder: "What should be looked at again?")

    var behaviour = Behaviour.working
    private var list: [DiffConversation]
    private var continuations: [AsyncStream<[DiffConversation]>.Continuation] = []
    private var nextID = 1

    init(conversations: [DiffConversation] = []) {
        list = conversations
    }

    var count: Int { list.count }

    /// Lines of the old file cannot be rewritten, so they get no "Suggest".
    func actions(for place: DiffCommentPlace) -> [DiffCommentAction] {
        place.range.side == .new ? [Self.note, Self.suggest, Self.flag] : [Self.note, Self.flag]
    }

    func conversations() -> AsyncStream<[DiffConversation]> {
        let (stream, continuation) = AsyncStream.makeStream(of: [DiffConversation].self)
        continuations.append(continuation)
        continuation.yield(list)
        return stream
    }

    private func publish(_ list: [DiffConversation]) {
        self.list = list
        for continuation in continuations { continuation.yield(list) }
    }

    private func finish() async throws {
        switch behaviour {
        case .working: break
        case .slow: try await Task.sleep(for: .seconds(3_600))
        case .failing: throw Failure()
        }
    }

    private func message(_ text: String, editedLines: String? = nil) -> DiffCommentMessage {
        defer { nextID += 1 }
        return DiffCommentMessage(id: "sent-\(nextID)", author: "You", date: Date(), markdown: text,
                                  editedLines: editedLines)
    }

    private func change(_ id: String, _ body: (DiffConversation) -> DiffConversation?) {
        publish(list.compactMap { $0.id == id ? body($0) : $0 })
    }

    private static func state(of action: DiffCommentAction) -> DiffConversationState {
        switch action.id {
        case suggest.id: DiffConversationState(label: "Suggestion", symbol: action.symbol, tone: .accent)
        case flag.id: DiffConversationState(label: "Flagged", symbol: action.symbol, tone: .caution)
        default: DiffConversationState(label: "Note", symbol: action.symbol)
        }
    }

    func submit(_ submission: DiffCommentSubmission) async throws {
        try await finish()
        let first = message(submission.message, editedLines: submission.editedLines)
        publish(list + [DiffConversation(id: "conversation-\(first.id)", place: submission.place,
                                         messages: [first], state: Self.state(of: submission.action))])
    }

    func reply(_ text: String, to conversation: DiffConversation.ID) async throws {
        try await finish()
        let reply = message(text)
        change(conversation) {
            DiffConversation(id: $0.id, place: $0.place, messages: $0.messages + [reply],
                             state: $0.state, isResolved: $0.isResolved)
        }
    }

    /// Anything can be marked done; only what the reader wrote can be changed.
    func operations(for conversation: DiffConversation, message: DiffCommentMessage?) -> DiffCommentOperations {
        guard let message else { return .resolve }
        return message.author == "You" && !message.isStreaming ? [.edit, .delete] : []
    }

    func edit(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID,
              to text: String) async throws {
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
        try await finish()
        change(conversation) { old in
            let kept = old.messages.filter { $0.id != message }
            return kept.isEmpty ? nil : DiffConversation(
                id: old.id, place: old.place, messages: kept, state: old.state, isResolved: old.isResolved)
        }
    }

    func setResolved(_ resolved: Bool, conversation: DiffConversation.ID) async throws {
        try await finish()
        change(conversation) {
            DiffConversation(
                id: $0.id, place: $0.place, messages: $0.messages,
                state: resolved
                    ? DiffConversationState(label: "Done", symbol: "checkmark.circle", tone: .positive)
                    : DiffConversationState(label: "Reopened", symbol: "arrow.uturn.backward"),
                isResolved: resolved)
        }
    }
}

/// One state of commenting the example can be captured in.
enum DemoCommentState: String, CaseIterable {
    /// The box under picked lines, with the actions and a note being written.
    case compose
    /// An edited copy of the picked lines, shown as a small diff.
    case suggest
    /// A note on its way to a slow backend.
    case sending
    /// A note the backend refused, kept with the error and a retry.
    case failed
    /// An unsent note behind its gutter mark, and an empty box elsewhere.
    case draft
    /// Conversations in place on both sides, one carrying a suggestion.
    case conversation
    /// A message whose text is still arriving.
    case streaming
    /// A reply being written under a conversation.
    case reply
    /// A conversation marked done and collapsed to one row.
    case collapsed
    /// A conversation whose lines are no longer in the diff.
    case missing
}

/// The commenting example `capture --comments <state>` shows: a small change
/// to a recipe, and one state of commenting on it.
@MainActor
struct DemoCommentExample {
    private static let patch = [
        "diff --git a/Recipe.swift b/Recipe.swift",
        "--- a/Recipe.swift",
        "+++ b/Recipe.swift",
        "@@ -1,12 +1,15 @@",
        " struct Recipe {",
        "     let name: String",
        "     var servings: Int",
        "     var ingredients: [Ingredient]",
        " ",
        "-    func scaled(to count: Int) -> Recipe {",
        "+    /// The same recipe for `count` people.",
        "+    func scaled(to count: Int) -> Recipe? {",
        "+        guard servings > 0, count > 0 else { return nil }",
        "         let factor = Double(count) / Double(servings)",
        "         var copy = self",
        "-        copy.ingredients = ingredients.map { $0.scaled(by: factor) }",
        "+        copy.servings = count",
        "+        copy.ingredients = ingredients.map { $0.scaled(by: factor).rounded() }",
        "         return copy",
        "     }",
        " }",
        "",
    ].joined(separator: "\n")

    static let document = DiffDocument(patch: Data(patch.utf8))

    let backend: DemoCommentBackend
    let drafts = DiffCommentMemoryDrafts()
    /// The lines to pick before the capture.
    let pick: DiffLineRange?
    /// Whether the box under the picked lines is sent before the capture.
    let sends: Bool

    private static let file = document.files[0]

    /// A place on the example's lines, with their text read from the patch as
    /// a host reads it: the numbered lines of the hunks, joined by newlines.
    static func place(_ side: DiffSide, _ first: Int, _ last: Int? = nil) -> DiffCommentPlace {
        let range = DiffLineRange(
            first: DiffLineAddress(file: file.id, side: side, lineNumber: first),
            last: DiffLineAddress(file: file.id, side: side, lineNumber: last ?? first))!
        let lines = file.hunks.flatMap(\.lines).filter {
            guard let number = side == .old ? $0.oldLineNumber : $0.newLineNumber else { return false }
            return number >= range.firstLine && number <= range.lastLine
        }
        return DiffCommentPlace(range: range,
                                text: lines.compactMap { document.text(in: $0.byteRange) }.joined(separator: "\n"))
    }

    private static func message(_ id: String, _ author: String, minute: Int, _ text: String,
                                editedLines: String? = nil, streaming: Bool = false) -> DiffCommentMessage {
        // A fixed morning, so two captures of one state are the same picture.
        let date = Date(timeIntervalSince1970: 1_798_797_600 + Double(minute) * 60)
        return DiffCommentMessage(id: id, author: author, date: date, markdown: text,
                                  editedLines: editedLines, isStreaming: streaming)
    }

    private static let guardLine = place(.new, 8)
    private static let roundedLine = place(.new, 12)

    private static let question = DiffConversation(
        id: "zero", place: guardLine,
        messages: [
            message("zero-1", "Mina", minute: 0,
                    "Is `nil` the right answer for zero people, or should that be an error the caller sees?"),
            message("zero-2", "You", minute: 6, """
            An error says more. Something like:

            ```
            throw ScalingError.noServings
            ```
            """),
        ],
        state: DiffConversationState(label: "Open", symbol: "bubble.left", tone: .accent))

    private static let suggestion = DiffConversation(
        id: "quarters", place: roundedLine,
        messages: [
            message("quarters-1", "Joss", minute: 12,
                    "Round to quarters, so a third of a teaspoon does not show up as **0.33**.",
                    editedLines: "        copy.ingredients = ingredients.map { $0.scaled(by: factor).rounded(to: .quarter) }"),
        ],
        state: DiffConversationState(label: "Suggestion", symbol: "pencil.line", tone: .accent))

    private static let oldSignature = DiffConversation(
        id: "signature", place: place(.old, 6),
        messages: [
            message("signature-1", "Mina", minute: 20,
                    "Two callers still expect the version that cannot fail."),
        ],
        state: DiffConversationState(label: "Flagged", symbol: "flag", tone: .caution))

    private static func resolved(_ conversation: DiffConversation) -> DiffConversation {
        DiffConversation(
            id: conversation.id, place: conversation.place, messages: conversation.messages,
            state: DiffConversationState(label: "Done", symbol: "checkmark.circle", tone: .positive),
            isResolved: true)
    }

    init(_ state: DemoCommentState) {
        var conversations: [DiffConversation] = []
        var pick: DiffLineRange?
        var sends = false
        let note = DiffCommentDraft(
            target: .place(Self.guardLine), action: DemoCommentBackend.note.id,
            message: "Worth a test for a recipe that serves nobody.")
        switch state {
        case .compose:
            drafts.save(note)
            pick = Self.guardLine.range
        case .suggest:
            let place = Self.place(.new, 11, 12)
            drafts.save(DiffCommentDraft(
                target: .place(place), action: DemoCommentBackend.suggest.id,
                message: "Set the ingredients first, then the count they were scaled for.",
                editedLines: """
                        copy.ingredients = ingredients.map { $0.scaled(by: factor).rounded() }
                        copy.servings = count
                """))
            pick = place.range
        case .sending, .failed:
            drafts.save(note)
            pick = Self.guardLine.range
            sends = true
        case .draft:
            drafts.save(note)
            pick = Self.roundedLine.range
        case .conversation:
            conversations = [Self.question, Self.suggestion, Self.oldSignature]
        case .streaming:
            let answer = Self.message("zero-3", "Mina", minute: 9, "Agreed. The two callers that", streaming: true)
            conversations = [DiffConversation(
                id: Self.question.id, place: Self.question.place, messages: Self.question.messages + [answer],
                state: DiffConversationState(label: "Answering", symbol: "ellipsis.bubble", tone: .accent))]
        case .reply:
            conversations = [Self.question]
            drafts.save(DiffCommentDraft(target: .reply(conversation: Self.question.id),
                                         message: "I will add the error and a test for it."))
        case .collapsed:
            conversations = [Self.resolved(Self.question), Self.suggestion]
        case .missing:
            // Written against a line the patch no longer has in this form.
            let before = DiffCommentPlace(
                range: Self.roundedLine.range,
                text: "        copy.ingredients = ingredients.map { $0.scaled(by: factor) }")
            conversations = [Self.question, DiffConversation(
                id: "unrounded", place: before,
                messages: [Self.message("unrounded-1", "Joss", minute: 3,
                                        "These come out with far too many decimals.")],
                state: DiffConversationState(label: "Open", symbol: "bubble.left", tone: .accent))]
        }
        backend = DemoCommentBackend(conversations: conversations)
        backend.behaviour = state == .sending ? .slow : state == .failed ? .failing : .working
        self.pick = pick
        self.sends = sends
    }
}
