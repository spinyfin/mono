import DiffModel
import Foundation

/// One thing a reader can do with picked lines, supplied by the host. The
/// viewer shows the title and symbol and collects what `collects` asks for; it
/// attaches no meaning to the action.
public struct DiffCommentAction: Identifiable, Hashable, Sendable {
    public enum Collects: Hashable, Sendable {
        /// A message.
        case message
        /// A message and an edited copy of the picked lines.
        case messageAndEditedLines
    }

    public let id: String
    public let title: String
    /// An SF Symbol name.
    public let symbol: String
    /// Shown in the empty message field.
    public let placeholder: String
    public let collects: Collects

    public init(id: String, title: String, symbol: String, placeholder: String,
                collects: Collects = .message) {
        self.id = id
        self.title = title
        self.symbol = symbol
        self.placeholder = placeholder
        self.collects = collects
    }
}

/// Lines of one side of one file, and the text they had when the place was
/// made. The viewer shows a conversation on its lines only while they still
/// hold this text.
public struct DiffCommentPlace: Hashable, Sendable {
    public let range: DiffLineRange
    /// The lines' text, joined by newlines, without a trailing newline.
    public let text: String

    public init(range: DiffLineRange, text: String) {
        self.range = range
        self.text = text
    }

    public var lines: [String] {
        text.splitOnLF()
    }
}

extension String {
    /// Split on U+000A, keeping a CR that precedes it as line content, matching
    /// DiffModel's treatment of CRLF files. A CRLF pair is one Swift Character,
    /// so splitting on Character newline would not keep the CR.
    package func splitOnLF() -> [String] {
        utf8.split(separator: UInt8(ascii: "\n"), omittingEmptySubsequences: false)
            .map { String(decoding: $0, as: UTF8.self) }
    }

    /// Split on CR, LF, or CRLF so a message that uses any of them keeps its
    /// line breaks, including the fences of a code block.
    package func splitOnAnyNewline(omittingEmptySubsequences: Bool = false) -> [String] {
        split(omittingEmptySubsequences: omittingEmptySubsequences, whereSeparator: \.isNewline)
            .map(String.init)
    }
}

public struct DiffCommentMessage: Identifiable, Hashable, Sendable {
    public let id: String
    public let author: String
    public let date: Date
    public let markdown: String
    /// An edited copy of the place's lines, shown as a small diff against them.
    public let editedLines: String?
    /// True while more text is on its way. The host publishes the message
    /// again as it grows.
    public let isStreaming: Bool

    public init(id: String, author: String, date: Date, markdown: String,
                editedLines: String? = nil, isStreaming: Bool = false) {
        self.id = id
        self.author = author
        self.date = date
        self.markdown = markdown
        self.editedLines = editedLines
        self.isStreaming = isStreaming
    }
}

/// How the host describes where a conversation stands. The viewer shows it and
/// never derives or changes it.
public struct DiffConversationState: Hashable, Sendable {
    public enum Tone: Hashable, Sendable { case neutral, accent, positive, caution, critical }

    public let label: String
    /// An SF Symbol name.
    public let symbol: String
    public let tone: Tone

    public init(label: String, symbol: String, tone: Tone = .neutral) {
        self.label = label
        self.symbol = symbol
        self.tone = tone
    }
}

public struct DiffConversation: Identifiable, Hashable, Sendable {
    public let id: String
    public let place: DiffCommentPlace
    public let messages: [DiffCommentMessage]
    public let state: DiffConversationState?
    /// A resolved conversation starts collapsed, and its resolve control
    /// offers to reopen it.
    public let isResolved: Bool

    public init(id: String, place: DiffCommentPlace, messages: [DiffCommentMessage],
                state: DiffConversationState? = nil, isResolved: Bool = false) {
        self.id = id
        self.place = place
        self.messages = messages
        self.state = state
        self.isResolved = isResolved
    }
}

/// What the reader wrote for one action on one place.
public struct DiffCommentSubmission: Hashable, Sendable {
    public let action: DiffCommentAction
    public let place: DiffCommentPlace
    public let message: String
    /// Set when the action collects edited lines.
    public let editedLines: String?

    public init(action: DiffCommentAction, place: DiffCommentPlace, message: String,
                editedLines: String? = nil) {
        self.action = action
        self.place = place
        self.message = message
        self.editedLines = editedLines
    }
}
