import SwiftUI

/// Who the shared transcript rows are talking about. The rows render both the
/// coordinator chat and a worker's conversation; only the names differ.
struct CoordinatorChatSpeakers: Equatable, Sendable {
    /// Header of a message the person at the keyboard wrote.
    var operatorName = "You"
    /// Header of the agent's own replies, completed and streaming.
    var agentName = "Coordinator"
    /// Header of a message the engine sent into the conversation.
    var engineName = "Engine"
    /// Divider under a turn the engine started.
    var engineTurnLabel = "Engine turn"
    var sessionStartedLabel = "Coordinator session started"
    var loginRequiredTitle = "Claude login required"
    var loginRequiredHint: String? = "Run `claude login` in a terminal, then reset the coordinator."
}

private struct CoordinatorChatSpeakersKey: EnvironmentKey {
    static let defaultValue = CoordinatorChatSpeakers()
}

extension EnvironmentValues {
    var coordinatorChatSpeakers: CoordinatorChatSpeakers {
        get { self[CoordinatorChatSpeakersKey.self] }
        set { self[CoordinatorChatSpeakersKey.self] = newValue }
    }
}
