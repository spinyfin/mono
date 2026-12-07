import Combine

/// Composer edits have their own publication boundary. Publishing them on the
/// conversation model dirties the transcript, including the environment of
/// every block in a large handoff, even when equatable message rows skip body.
/// Owned by the model so text and images survive panel collapse and reconnect.
@MainActor
final class CoordinatorChatDraft: ObservableObject {
    @Published var text = ""
    @Published var attachments: [CoordinatorChatDraftAttachment] = []
}
