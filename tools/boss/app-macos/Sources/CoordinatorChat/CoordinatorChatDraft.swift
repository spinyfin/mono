import Combine
import Foundation

/// Composer edits have their own publication boundary. Publishing them on the
/// conversation model dirties the transcript, including the environment of
/// every block in a large handoff, even when equatable message rows skip body.
/// Owned by the model so text and images survive panel collapse and reconnect.
///
/// Ordinary single-line keystrokes update `text` in place without emitting
/// `objectWillChange`; SwiftUI observers only wake when empty/non-blank state
/// flips, an attachment changes, an external write replaces `text`, or wrapping
/// changes the measured composer height.
@MainActor
final class CoordinatorChatDraft: ObservableObject {
    var text = "" {
        didSet {
            guard text != oldValue else { return }
            syncDerivedFlags(notifyExternalWrite: !isUpdatingFromEditor)
        }
    }

    @Published private(set) var isEmpty = true
    @Published private(set) var hasNonBlankText = false
    @Published private(set) var externalRevision: UInt64 = 0
    @Published private(set) var layoutRevision: UInt64 = 0
    @Published var attachments: [CoordinatorChatDraftAttachment] = []

    private var isUpdatingFromEditor = false

    func updateFromEditor(_ next: String, heightChanged: Bool) {
        isUpdatingFromEditor = true
        text = next
        isUpdatingFromEditor = false
        if heightChanged {
            layoutRevision &+= 1
        }
    }

    private func syncDerivedFlags(notifyExternalWrite: Bool) {
        let nextEmpty = text.isEmpty
        if isEmpty != nextEmpty {
            isEmpty = nextEmpty
        }
        let nextNonBlank = !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        if hasNonBlankText != nextNonBlank {
            hasNonBlankText = nextNonBlank
        }
        if notifyExternalWrite {
            externalRevision &+= 1
            layoutRevision &+= 1
        }
    }
}
