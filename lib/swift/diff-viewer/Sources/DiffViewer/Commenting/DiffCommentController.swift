import AppKit
import DiffCommenting
import DiffModel
import SwiftUI

/// Identities of the marks and content commenting adds to a diff view. A
/// host's own marks and inline content must not start with `prefix`.
package enum DiffCommentID {
    package static let prefix = "diff-comment/"
    package static let composer = prefix + "composer"

    package static func conversation(_ id: String) -> String { prefix + "c/" + id }

    package static func missing(_ file: DiffFileID) -> String {
        prefix + "missing/" + (file.oldPath ?? "") + "\u{1f}" + (file.newPath ?? "")
    }

    package static func draft(_ place: DiffCommentPlace) -> String {
        let range = place.range
        let side = range.side == .old ? "old" : "new"
        return prefix + "draft/" + (range.file.oldPath ?? "") + "\u{1f}" + (range.file.newPath ?? "")
            + "\u{1f}\(side)\u{1f}\(range.firstLine)\u{1f}\(range.lastLine)"
    }

    package static func owns(_ id: String) -> Bool { id.hasPrefix(prefix) }
}

/// Runs commenting for one diff view: follows the backend's conversations,
/// decides where each is shown, and carries out what the views ask for. It is
/// created when a host supplies a backend and does not exist otherwise.
@MainActor
package final class DiffCommentController {
    private weak var view: DiffNSView?
    package let backend: any DiffCommentBackend
    var drafts: any DiffCommentDraftStore {
        didSet { if drafts !== oldValue { draftStoreChanged() } }
    }
    package let style = DiffCommentStyle()

    package private(set) var conversations: [DiffConversation] = []
    package private(set) var models: [String: DiffConversationModel] = [:]
    /// The box under the picked lines, when there is one.
    package private(set) var activeComposer: DiffCommentComposer?
    /// The conversation the keyboard acts on.
    package private(set) var currentConversation: String?
    /// True once the backend has published its first list.
    package private(set) var hasConversations = false

    /// What the diff view adds to the host's own marks and inline content.
    package private(set) var marks: [DiffLineMark] = []
    package private(set) var conversationMarks: [DiffLineMark] = []
    package private(set) var inlineContent: [DiffInlineContent] = []
    package private(set) var missing: [DiffFileID: DiffMissingCommentsModel] = [:]

    /// Composers kept while they are shown, being sent, or showing a failure.
    private var composers: [DiffCommentDraft.Target: DiffCommentComposer] = [:]
    private var placements: [String: (place: DiffCommentPlace, placement: DiffCommentPlacement)] = [:]
    /// Conversations the layout found no line for, with the range it looked at.
    private var absent: [String: DiffLineRange] = [:]
    private var structure: [StructureEntry] = []
    private var subscription: Task<Void, Never>?

    private struct StructureEntry: Equatable {
        let id: String
        let range: DiffLineRange?
        let address: DiffLineAddress
        let token: ObjectIdentifier?
    }

    init(view: DiffNSView, backend: any DiffCommentBackend, drafts: any DiffCommentDraftStore) {
        self.view = view
        self.backend = backend
        self.drafts = drafts
    }

    isolated deinit {
        subscription?.cancel()
    }

    func start() {
        guard subscription == nil else { return }
        let stream = backend.conversations()
        subscription = Task { [weak self] in
            for await list in stream {
                guard let self else { return }
                self.receive(list)
            }
        }
        pickChanged(focus: false)
    }

    func stop() {
        subscription?.cancel()
        subscription = nil
    }

    // MARK: Conversations

    private func receive(_ list: [DiffConversation]) {
        var seen: Set<String> = []
        let unique = list.filter { seen.insert($0.id).inserted }
        conversations = unique
        hasConversations = true
        for conversation in unique {
            let model: DiffConversationModel
            if let existing = models[conversation.id] {
                model = existing
                if model.conversation.isResolved != conversation.isResolved {
                    model.isCollapsed = conversation.isResolved
                }
                if model.conversation != conversation { model.conversation = conversation }
            } else {
                model = DiffConversationModel(conversation: conversation, controller: self)
                models[conversation.id] = model
                if drafts.draft(for: .reply(conversation: conversation.id)) != nil {
                    startReply(to: conversation.id, focus: false)
                }
            }
            updateOperations(of: model)
            if let editing = model.editing, case let .edit(_, message) = editing.target,
               !conversation.messages.contains(where: { $0.id == message }), !editing.isSubmitting {
                close(editing)
            }
        }
        for (id, model) in models where !seen.contains(id) {
            for composer in [model.reply, model.editing].compactMap({ $0 }) where !composer.isSubmitting {
                composers[composer.target] = nil
            }
            models[id] = nil
            placements[id] = nil
            absent[DiffCommentID.conversation(id)] = nil
        }
        if let currentConversation, !seen.contains(currentConversation) { setCurrent(nil) }
        refresh()
    }

    private func updateOperations(of model: DiffConversationModel) {
        let conversation = model.conversation
        let canResolve = backend.operations(for: conversation, message: nil).contains(.resolve)
        if model.canResolve != canResolve { model.canResolve = canResolve }
        var operations: [String: DiffCommentOperations] = [:]
        for message in conversation.messages {
            let supported = backend.operations(for: conversation, message: message)
                .intersection([.edit, .delete])
            if !supported.isEmpty { operations[message.id] = supported }
        }
        if model.messageOperations != operations { model.messageOperations = operations }
    }

    // MARK: Placement

    /// The layout has classified the content it was given. `missing` holds
    /// the commenting items whose line is not in the diff.
    func layoutSettled(missing: Set<String>) {
        placements.removeAll()
        for conversation in conversations {
            let id = DiffCommentID.conversation(conversation.id)
            if missing.contains(id) { absent[id] = conversation.place.range }
        }
        refresh()
    }

    /// The document was replaced: every place is looked up again.
    func documentChanged() {
        placements.removeAll()
        absent.removeAll()
        pickChanged(focus: false)
        refresh()
    }

    private func placement(of conversation: DiffConversation, in view: DiffNSView) -> DiffCommentPlacement {
        if let cached = placements[conversation.id], cached.place == conversation.place {
            return cached.placement
        }
        let placement = DiffCommentPlacement.resolve(conversation.place) { view.commentLine(at: $0) }
        placements[conversation.id] = (conversation.place, placement)
        return placement
    }

    /// Works out the marks and inline content for the current conversations,
    /// drafts and pick, and hands them to the view when their shape changed.
    /// What a conversation says reaches its view through its model instead.
    private func refresh() {
        guard let view else { return }
        var items: [DiffInlineContent] = []
        var marks: [DiffLineMark] = []
        var conversationMarks: [DiffLineMark] = []
        var missingByFile: [DiffFileID: [DiffConversationModel]] = [:]
        var missingOrder: [DiffFileID] = []
        let style = style

        for conversation in conversations {
            guard let model = models[conversation.id] else { continue }
            let range = conversation.place.range
            guard view.hasCommentFile(range.file) else { continue }
            let inlineID = DiffCommentID.conversation(conversation.id)
            var placement = placement(of: conversation, in: view)
            if let gone = absent[inlineID] {
                if gone == range { placement = .missing } else { absent[inlineID] = nil }
            }
            if placement == .missing {
                if missingByFile[range.file] == nil { missingOrder.append(range.file) }
                missingByFile[range.file, default: []].append(model)
                if model.isPlaced { model.isPlaced = false }
                continue
            }
            if !model.isPlaced { model.isPlaced = true }
            var item = DiffInlineContent(id: inlineID, range: range) {
                DiffConversationCard(model: model, style: style)
            }
            item.rootToken = ObjectIdentifier(model)
            items.append(item)
            let count = conversation.messages.count
            let state = conversation.state.map { ", \($0.label)" } ?? ""
            let mark = DiffLineMark(
                id: inlineID, address: range.last, symbol: conversation.isResolved ? "✓" : "●",
                accessibilityLabel: "Conversation, \(count) \(count == 1 ? "message" : "messages")\(state)",
                count: count)
            marks.append(mark)
            conversationMarks.append(mark)
        }

        let activePlace = activeComposer?.place
        for draft in drafts.drafts() {
            guard case let .place(place) = draft.target, place != activePlace, !draft.isEmpty,
                  view.hasCommentFile(place.range.file),
                  DiffCommentPlacement.resolve(place, line: { view.commentLine(at: $0) }) == .placed
            else { continue }
            marks.append(DiffLineMark(id: DiffCommentID.draft(place), address: place.range.last,
                                      symbol: "✎", accessibilityLabel: "Unsent draft"))
        }

        if let composer = activeComposer, let place = composer.place {
            var item = DiffInlineContent(id: DiffCommentID.composer, range: place.range) {
                DiffCommentComposerBox(composer: composer, style: style)
            }
            item.rootToken = ObjectIdentifier(composer)
            items.append(item)
        }

        var missingModels: [DiffFileID: DiffMissingCommentsModel] = [:]
        for file in missingOrder {
            guard let models = missingByFile[file], let anchor = view.commentMissingAnchor(in: file) else {
                continue
            }
            let list = missing[file] ?? DiffMissingCommentsModel()
            if list.conversations.map(\.id) != models.map(\.id) { list.conversations = models }
            missingModels[file] = list
            var item = DiffInlineContent(id: DiffCommentID.missing(file), address: anchor) {
                DiffMissingCommentsList(model: list, style: style)
            }
            item.rootToken = ObjectIdentifier(list)
            items.append(item)
        }
        missing = missingModels

        let structure = items.map {
            StructureEntry(id: $0.id, range: $0.range, address: $0.address, token: $0.rootToken)
        }
        let marksChanged = marks != self.marks
        let contentChanged = structure != self.structure
        self.marks = marks
        self.conversationMarks = conversationMarks
        if contentChanged {
            self.structure = structure
            inlineContent = items
        }
        if marksChanged || contentChanged {
            view.commentingChanged(marks: marksChanged, content: contentChanged)
        }
    }

    // MARK: The pick and its composer

    /// The picked range changed, by the reader or by the host.
    func pickChanged(focus: Bool) {
        guard let view else { return }
        let place = view.pickedRange.flatMap { view.commentPlace(for: $0) }
        let previous = activeComposer
        if previous?.place == place {
            if focus { focusComposer() }
            return
        }
        var next: DiffCommentComposer?
        if let place {
            let target = DiffCommentDraft.Target.place(place)
            if let kept = composers[target] {
                next = kept
            } else {
                let actions = backend.actions(for: place)
                if !actions.isEmpty {
                    var draft = drafts.draft(for: target)
                    // Growing or shrinking a pick keeps what was being written.
                    if draft == nil, let previous, let old = previous.place, !previous.isSubmitting,
                       previous.editedLines == nil, previous.hasMessage, overlaps(old.range, place.range) {
                        draft = DiffCommentDraft(target: target, action: previous.actionID,
                                                 message: previous.message)
                        drafts.removeDraft(for: previous.target)
                        drafts.save(draft ?? DiffCommentDraft(target: target))
                    }
                    next = makeComposer(target: target, actions: actions, draft: draft)
                }
            }
        }
        if let previous, previous !== next, !previous.isSubmitting, previous.error == nil {
            composers[previous.target] = nil
        }
        activeComposer = next
        if focus, let next { next.focusRequest += 1 }
        refresh()
    }

    private func overlaps(_ left: DiffLineRange, _ right: DiffLineRange) -> Bool {
        left.file == right.file && left.side == right.side
            && left.firstLine <= right.lastLine && right.firstLine <= left.lastLine
    }

    private func makeComposer(target: DiffCommentDraft.Target, actions: [DiffCommentAction],
                              draft: DiffCommentDraft?, initialMessage: String = "") -> DiffCommentComposer {
        let composer = DiffCommentComposer(target: target, actions: actions, draft: draft,
                                           initialMessage: initialMessage)
        composer.onChange = { [weak self] in self?.save($0) }
        composer.onSubmit = { [weak self] in self?.submit($0) }
        composer.onCancel = { [weak self] in self?.cancel($0) }
        composers[target] = composer
        return composer
    }

    private func save(_ composer: DiffCommentComposer) {
        let draft = composer.draft
        if draft.isEmpty {
            drafts.removeDraft(for: composer.target)
        } else {
            drafts.save(draft)
        }
    }

    private func draftStoreChanged() {
        for composer in composers.values { save(composer) }
        refresh()
    }

    /// Moves the keyboard into the box under the picked lines.
    func focusComposer() {
        activeComposer?.focusRequest += 1
    }

    // MARK: Sending

    private func submit(_ composer: DiffCommentComposer) {
        guard composer.canSubmit else { return }
        composer.isSubmitting = true
        composer.error = nil
        let target = composer.target
        let message = composer.message
        let submission: DiffCommentSubmission? = {
            guard let place = composer.place, let action = composer.action else { return nil }
            return DiffCommentSubmission(action: action, place: place, message: message,
                                         editedLines: composer.submittedLines)
        }()
        Task { [self] in
            do {
                switch target {
                case .place:
                    guard let submission else { return }
                    try await backend.submit(submission)
                case let .reply(conversation):
                    try await backend.reply(message, to: conversation)
                case let .edit(conversation, edited):
                    try await backend.edit(edited, in: conversation, to: message)
                }
                composer.isSubmitting = false
                sent(composer)
            } catch {
                composer.isSubmitting = false
                composer.error = Self.describe(error)
                announce("Not sent. \(composer.error ?? "")")
                // The draft is still stored; a box that is no longer on
                // screen stays reachable through its draft mark.
                if composer.place != nil, composer !== activeComposer { refresh() }
            }
        }
    }

    private func sent(_ composer: DiffCommentComposer) {
        drafts.removeDraft(for: composer.target)
        announce("Sent")
        let hadFocus = view?.inlineContentHasFocus ?? false
        switch composer.target {
        case .place:
            composers[composer.target] = nil
            if composer === activeComposer {
                // Clearing the pick closes the box through `pickChanged`.
                if view?.pickedRange != nil {
                    view?.clearPickedRange()
                } else {
                    activeComposer = nil
                    refresh()
                }
                if hadFocus, let view { view.window?.makeFirstResponder(view) }
            } else {
                refresh()
            }
        case .reply, .edit:
            close(composer)
            if hadFocus, let view { view.window?.makeFirstResponder(view) }
        }
    }

    private func cancel(_ composer: DiffCommentComposer) {
        guard !composer.isSubmitting else { return }
        drafts.removeDraft(for: composer.target)
        let hadFocus = view?.inlineContentHasFocus ?? false
        switch composer.target {
        case .place:
            composers[composer.target] = nil
            if composer === activeComposer {
                if view?.pickedRange != nil {
                    view?.clearPickedRange()
                } else {
                    activeComposer = nil
                    refresh()
                }
            } else {
                refresh()
            }
        case .reply, .edit:
            close(composer)
        }
        if hadFocus, let view { view.window?.makeFirstResponder(view) }
    }

    /// Removes a reply or edit box from its conversation.
    private func close(_ composer: DiffCommentComposer) {
        composers[composer.target] = nil
        switch composer.target {
        case let .reply(conversation):
            if models[conversation]?.reply === composer { models[conversation]?.reply = nil }
        case let .edit(conversation, _):
            if models[conversation]?.editing === composer { models[conversation]?.editing = nil }
        case .place:
            break
        }
    }

    private static func describe(_ error: any Error) -> String {
        let text = error.localizedDescription
        return text.isEmpty ? "It could not be sent." : text
    }

    private func announce(_ text: String) {
        guard let view, view.window != nil else { return }
        NSAccessibility.post(element: view, notification: .announcementRequested,
                             userInfo: [.announcement: text, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
    }

    // MARK: What the views ask for

    func startReply(to id: String, focus: Bool) {
        guard let model = models[id] else { return }
        if model.isCollapsed, focus { model.isCollapsed = false }
        if model.reply == nil {
            let target = DiffCommentDraft.Target.reply(conversation: id)
            model.reply = composers[target]
                ?? makeComposer(target: target, actions: [], draft: drafts.draft(for: target))
        }
        if focus {
            setCurrent(id)
            model.reply?.focusRequest += 1
        }
    }

    func startEditing(_ message: String, in id: String) {
        guard let model = models[id],
              let original = model.conversation.messages.first(where: { $0.id == message }) else { return }
        if let editing = model.editing {
            guard !editing.isSubmitting else { return }
            close(editing)
        }
        let target = DiffCommentDraft.Target.edit(conversation: id, message: message)
        let composer = composers[target]
            ?? makeComposer(target: target, actions: [], draft: drafts.draft(for: target),
                            initialMessage: original.markdown)
        model.editing = composer
        composer.focusRequest += 1
    }

    func delete(_ message: String, in id: String) {
        guard let model = models[id], !model.isBusy else { return }
        model.confirmingDelete = nil
        run(on: model) { [backend] in try await backend.delete(message, in: id) }
    }

    func setResolved(_ resolved: Bool, conversation id: String) {
        guard let model = models[id], !model.isBusy else { return }
        run(on: model) { [backend] in try await backend.setResolved(resolved, conversation: id) }
    }

    private func run(on model: DiffConversationModel, _ operation: @escaping @MainActor () async throws -> Void) {
        model.isBusy = true
        model.error = nil
        Task { [self] in
            do {
                try await operation()
                model.isBusy = false
            } catch {
                model.isBusy = false
                model.error = Self.describe(error)
                announce(model.error ?? "")
            }
        }
    }

    func toggleCollapsed(_ id: String) {
        guard let model = models[id] else { return }
        model.isCollapsed.toggle()
        setCurrent(id)
    }

    private func setCurrent(_ id: String?) {
        guard currentConversation != id else { return }
        if let currentConversation { models[currentConversation]?.isCurrent = false }
        currentConversation = id
        if let id { models[id]?.isCurrent = true }
    }

    /// A gutter mark commenting added was clicked.
    func clicked(_ mark: DiffLineMark) {
        if let conversation = conversationMarks.first(where: { $0.id == mark.id }),
           let id = conversationID(of: conversation) {
            toggleCollapsed(id)
            return
        }
        for draft in drafts.drafts() {
            guard case let .place(place) = draft.target, DiffCommentID.draft(place) == mark.id else { continue }
            view?.commitPickedRange(place.range)
            focusComposer()
            return
        }
    }

    private func conversationID(of mark: DiffLineMark) -> String? {
        conversations.first { DiffCommentID.conversation($0.id) == mark.id }?.id
    }

    // MARK: Moving between conversations

    /// Scrolls to the next or previous conversation from where the view is.
    func showConversation(forward: Bool) {
        guard let view, let mark = view.showMark(forward: forward, among: conversationMarks) else { return }
        setCurrent(conversationID(of: mark))
    }

    /// Scrolls to the conversation after or before `id`, in reading order.
    func showConversation(from id: String, forward: Bool) {
        guard let view else { return }
        let ordered = view.orderedMarks(conversationMarks)
        guard !ordered.isEmpty else { return }
        let index = ordered.firstIndex { $0.id == DiffCommentID.conversation(id) }
        let next: Int
        if let index {
            next = (index + (forward ? 1 : ordered.count - 1)) % ordered.count
        } else {
            next = forward ? 0 : ordered.count - 1
        }
        view.show(mark: ordered[next])
        setCurrent(conversationID(of: ordered[next]))
    }

    /// The conversation keyboard commands act on: the one last shown or
    /// used, otherwise the first one on screen.
    func conversationForKeyboard() -> String? {
        if let currentConversation, models[currentConversation]?.isPlaced == true { return currentConversation }
        guard let view, let mark = view.firstVisibleMark(among: conversationMarks) else { return nil }
        let id = conversationID(of: mark)
        setCurrent(id)
        return id
    }
}
