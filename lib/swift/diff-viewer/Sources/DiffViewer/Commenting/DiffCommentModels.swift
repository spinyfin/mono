import AppKit
import DiffCommenting
import DiffModel
import SwiftUI

/// What the commenting views read from the diff view: its theme and the
/// host's replacement for how a message is drawn.
@MainActor
package final class DiffCommentStyle: ObservableObject {
    @Published package var theme: DiffTheme = .system
    @Published var messageContent: ((DiffCommentMessage, DiffConversation) -> AnyView)?

    func color(_ tone: DiffConversationState.Tone) -> Color {
        switch tone {
        case .neutral: Color(nsColor: theme.secondaryText)
        case .accent: Color(nsColor: theme.commentAccent)
        case .positive: Color(nsColor: theme.additionText)
        case .caution: Color(nsColor: theme.commentCaution)
        case .critical: Color(nsColor: theme.deletionText)
        }
    }
}

/// One box being written in: a new comment on picked lines, a reply, or an
/// edit of a message. It outlives the view that shows it while its text is
/// being sent, so a failure can be shown and retried.
@MainActor
package final class DiffCommentComposer: ObservableObject, Identifiable {
    package let target: DiffCommentDraft.Target
    /// The actions offered for a new comment. Empty for a reply or an edit.
    package let actions: [DiffCommentAction]
    @Published package var actionID: String? {
        didSet { if actionID != oldValue { changed() } }
    }
    @Published package var message: String {
        didSet { if message != oldValue { changed() } }
    }
    /// The edited copy of the picked lines. Nil until the lines are changed.
    @Published package var editedLines: String? {
        didSet { if editedLines != oldValue { changed() } }
    }
    @Published package internal(set) var isSubmitting = false
    @Published package internal(set) var error: String?
    /// Raised to move the keyboard into the message field. The field records
    /// the value it has acted on in `focusServed`.
    @Published package internal(set) var focusRequest = 0
    var focusServed = 0

    var onChange: ((DiffCommentComposer) -> Void)?
    var onSubmit: ((DiffCommentComposer) -> Void)?
    var onCancel: ((DiffCommentComposer) -> Void)?

    init(target: DiffCommentDraft.Target, actions: [DiffCommentAction], draft: DiffCommentDraft?,
         initialMessage: String = "") {
        self.target = target
        self.actions = actions
        let stored = draft?.action.flatMap { id in actions.first { $0.id == id } }
        actionID = (stored ?? actions.first)?.id
        message = draft?.message ?? initialMessage
        editedLines = draft?.editedLines
    }

    package var place: DiffCommentPlace? {
        if case let .place(place) = target { return place }
        return nil
    }

    package var action: DiffCommentAction? {
        actions.first { $0.id == actionID }
    }

    package var collectsEditedLines: Bool {
        action?.collects == .messageAndEditedLines && place != nil
    }

    /// The edited copy as shown in its field: the picked lines until changed.
    package var linesText: String {
        get { editedLines ?? place?.text ?? "" }
        set { editedLines = newValue == place?.text ? nil : newValue }
    }

    /// The edited copy to send: nil when the action does not collect one.
    package var submittedLines: String? {
        collectsEditedLines ? linesText : nil
    }

    package var hasMessage: Bool { !message.allSatisfy(\.isWhitespace) }

    package var canSubmit: Bool {
        guard !isSubmitting else { return false }
        if case .place = target, action == nil { return false }
        return hasMessage || (collectsEditedLines && editedLines != nil)
    }

    package var draft: DiffCommentDraft {
        DiffCommentDraft(target: target, action: actionID, message: message,
                         editedLines: editedLines)
    }

    package func submit() {
        guard canSubmit else { return }
        onSubmit?(self)
    }

    package func cancel() {
        onCancel?(self)
    }

    private func changed() {
        if error != nil, !isSubmitting { error = nil }
        onChange?(self)
    }
}

/// One conversation as the views show it.
@MainActor
package final class DiffConversationModel: ObservableObject, Identifiable {
    package nonisolated let id: String
    @Published package internal(set) var conversation: DiffConversation
    @Published package internal(set) var isCollapsed: Bool
    @Published package internal(set) var reply: DiffCommentComposer?
    @Published package internal(set) var editing: DiffCommentComposer?
    @Published package internal(set) var error: String?
    @Published package internal(set) var isBusy = false
    /// The message whose deletion is waiting to be confirmed.
    @Published package internal(set) var confirmingDelete: String?
    @Published package internal(set) var isCurrent = false
    @Published package internal(set) var canResolve = false
    @Published package internal(set) var messageOperations: [String: DiffCommentOperations] = [:]
    /// False in the list of conversations whose lines are gone, where there
    /// is nowhere to move between conversations from.
    @Published package internal(set) var isPlaced = true

    weak var controller: DiffCommentController?

    init(conversation: DiffConversation, controller: DiffCommentController) {
        id = conversation.id
        self.conversation = conversation
        isCollapsed = conversation.isResolved
        self.controller = controller
    }

    package func toggleCollapsed() { controller?.toggleCollapsed(id) }
    package func startReply() { controller?.startReply(to: id, focus: true) }
    package func startEditing(_ message: DiffCommentMessage) { controller?.startEditing(message.id, in: id) }
    package func askToDelete(_ message: DiffCommentMessage) { confirmingDelete = message.id }
    package func cancelDelete() { confirmingDelete = nil }
    package func delete(_ message: DiffCommentMessage) { controller?.delete(message.id, in: id) }
    package func setResolved(_ resolved: Bool) { controller?.setResolved(resolved, conversation: id) }
    package func showNeighbour(forward: Bool) { controller?.showConversation(from: id, forward: forward) }
    package func dismissError() { error = nil }

    package func operations(for message: DiffCommentMessage) -> DiffCommentOperations {
        messageOperations[message.id] ?? []
    }
}

/// The conversations of one file whose lines are no longer in the diff, and
/// unsent drafts whose lines went the same way.
@MainActor
package final class DiffMissingCommentsModel: ObservableObject {
    @Published package internal(set) var conversations: [DiffConversationModel] = []
    @Published package internal(set) var drafts: [DiffCommentComposer] = []
}
