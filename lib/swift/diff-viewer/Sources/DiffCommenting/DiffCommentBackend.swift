import Foundation

/// The operations a backend may leave out. The viewer shows a control only for
/// an operation the backend says it supports.
public struct DiffCommentOperations: OptionSet, Hashable, Sendable {
    public let rawValue: Int

    public init(rawValue: Int) { self.rawValue = rawValue }

    public static let edit = DiffCommentOperations(rawValue: 1 << 0)
    public static let delete = DiffCommentOperations(rawValue: 1 << 1)
    public static let resolve = DiffCommentOperations(rawValue: 1 << 2)
}

public enum DiffCommentError: Error, LocalizedError, Equatable {
    /// Thrown by the default implementation of an optional operation.
    case unsupported

    public var errorDescription: String? { "This is not supported here." }
}

/// Where conversations come from and go to. The host implements it; the viewer
/// calls it from the main actor and shows whatever it publishes.
///
/// Every operation may take time and may throw. Until it returns the viewer
/// shows it as in progress; when it throws, the viewer keeps what was written,
/// shows the error's `localizedDescription` and offers to try again. A
/// successful operation shows up when the backend next publishes conversations.
@MainActor
public protocol DiffCommentBackend: AnyObject {
    /// The actions to offer for picked lines, in order; the first is chosen to
    /// start with. Empty offers nothing for those lines.
    func actions(for place: DiffCommentPlace) -> [DiffCommentAction]

    /// Every conversation, published again whenever one changes: the stream
    /// yields the current list at once, then a complete new list after each
    /// change, including each step of a message whose text arrives gradually.
    func conversations() -> AsyncStream<[DiffConversation]>

    func submit(_ submission: DiffCommentSubmission) async throws

    func reply(_ text: String, to conversation: DiffConversation.ID) async throws

    /// Which optional operations apply. With a message, the viewer asks about
    /// `.edit` and `.delete` of that message; with nil, about `.resolve` of the
    /// conversation. The default supports none.
    func operations(for conversation: DiffConversation, message: DiffCommentMessage?) -> DiffCommentOperations

    func edit(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID,
              to text: String) async throws

    func delete(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID) async throws

    func setResolved(_ resolved: Bool, conversation: DiffConversation.ID) async throws
}

extension DiffCommentBackend {
    public func operations(for conversation: DiffConversation,
                           message: DiffCommentMessage?) -> DiffCommentOperations { [] }

    public func edit(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID,
                     to text: String) async throws {
        throw DiffCommentError.unsupported
    }

    public func delete(_ message: DiffCommentMessage.ID, in conversation: DiffConversation.ID) async throws {
        throw DiffCommentError.unsupported
    }

    public func setResolved(_ resolved: Bool, conversation: DiffConversation.ID) async throws {
        throw DiffCommentError.unsupported
    }
}
