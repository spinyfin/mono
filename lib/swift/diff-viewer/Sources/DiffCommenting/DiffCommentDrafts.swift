import Foundation

/// Text the reader has written and not yet sent.
public struct DiffCommentDraft: Hashable, Sendable {
    /// What the draft is for. There is at most one draft for each target.
    public enum Target: Hashable, Sendable {
        case place(DiffCommentPlace)
        case reply(conversation: String)
        case edit(conversation: String, message: String)
    }

    public let target: Target
    /// The chosen action, for a draft on a place.
    public var action: String?
    public var message: String
    /// The edited copy of the lines, once the reader has changed it.
    public var editedLines: String?

    public init(target: Target, action: String? = nil, message: String = "", editedLines: String? = nil) {
        self.target = target
        self.action = action
        self.message = message
        self.editedLines = editedLines
    }

    /// True when there is nothing worth keeping.
    public var isEmpty: Bool {
        message.allSatisfy(\.isWhitespace) && editedLines == nil
    }
}

/// Keeps drafts. The viewer saves on every change and removes a draft once it
/// has been sent or emptied, so a store that writes to disk keeps drafts across
/// launches.
@MainActor
public protocol DiffCommentDraftStore: AnyObject {
    func drafts() -> [DiffCommentDraft]
    func save(_ draft: DiffCommentDraft)
    func removeDraft(for target: DiffCommentDraft.Target)
}

extension DiffCommentDraftStore {
    public func draft(for target: DiffCommentDraft.Target) -> DiffCommentDraft? {
        drafts().first { $0.target == target }
    }
}

/// The default store: drafts last as long as the store does.
@MainActor
public final class DiffCommentMemoryDrafts: DiffCommentDraftStore {
    private var order: [DiffCommentDraft.Target] = []
    private var stored: [DiffCommentDraft.Target: DiffCommentDraft] = [:]

    public init() {}

    public func drafts() -> [DiffCommentDraft] { order.compactMap { stored[$0] } }

    public func save(_ draft: DiffCommentDraft) {
        if stored.updateValue(draft, forKey: draft.target) == nil { order.append(draft.target) }
    }

    public func removeDraft(for target: DiffCommentDraft.Target) {
        guard stored.removeValue(forKey: target) != nil else { return }
        order.removeAll { $0 == target }
    }
}
