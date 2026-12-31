import SwiftUI

// "Clear chat": the engine stops sending what was shown, and can bring it back.
// The coordinator session, its memory and its work are not touched.

extension CoordinatorChatModel {
    var canClearChat: Bool { clearState != nil && isConnected }

    var canShowEarlierMessages: Bool { canClearChat && clearState?.cleared == true }

    func clearChat() {
        guard canClearChat else { return }
        _ = setCleared(true)
    }

    func showEarlierMessages() {
        guard canShowEarlierMessages else { return }
        _ = setCleared(false)
    }

    /// A clear or restore pushed by the engine, from this device or another.
    func applyPushedClearState(_ next: CoordinatorChatClearState) {
        guard noteClearState(next) else { return }
        // A fetch already in flight may have been answered before the change.
        supersedePendingFetch()
        requestFetch(afterSeq: 0)
    }

    /// Records what the engine now shows. Returns true when what is loaded came
    /// from another view; history is then reloaded here, and the caller must
    /// replace the live items with a full fetch.
    func noteClearState(_ next: CoordinatorChatClearState?) -> Bool {
        let previous = clearState
        guard previous != next else { return false }
        clearState = next
        let changed: Bool
        if let previous {
            changed = next.map { $0.revision != previous.revision } ?? previous.cleared
        } else {
            changed = hasCompletedInitialFetch && next?.cleared == true
        }
        guard changed else { return false }
        // Stays zero until a full fetch lands, so a dropped one is asked for again.
        lastFetchedSeq = 0
        discardLoadedHistory()
        return true
    }
}

/// Sits in the status row. Unlike resetting the coordinator, this only tidies
/// what the chat shows, so it asks for no confirmation.
struct CoordinatorChatClearButton: View {
    let model: CoordinatorChatModel

    var body: some View {
        if model.viewSlices.status.canClearChat {
            Button {
                model.clearChat()
            } label: {
                Label("Clear chat", systemImage: "eraser")
                    .font(.caption)
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help("Hide the messages shown now. The coordinator keeps its memory and carries on working.")
            .accessibilityIdentifier("coordinator-chat-clear")
        }
    }
}

/// Undoes a clear, from the top of the chat.
struct CoordinatorChatShowEarlierButton: View {
    let model: CoordinatorChatModel

    var body: some View {
        if model.viewSlices.pagination.canShowEarlierMessages {
            Button {
                model.showEarlierMessages()
            } label: {
                Label("Show earlier messages", systemImage: "arrow.uturn.backward")
                    .font(.caption2)
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .frame(maxWidth: .infinity)
            .padding(.vertical, 6)
            .accessibilityIdentifier("coordinator-chat-show-earlier")
        }
    }
}
