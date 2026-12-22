import SwiftUI

struct CoordinatorChatWithdrawalFooter: View {
    let message: CoordinatorChatOutgoingMessage
    let queuedLabel: String
    let onCancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 8) {
                Label(statusText, systemImage: message.withdrawal == .pending ? "hourglass" : "clock")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityIdentifier("coordinator-chat-outgoing-queued")
                if message.cancellationAllowed && message.withdrawal != .deliveryStarted {
                    Button(buttonTitle, action: onCancel)
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .fixedSize()
                        .disabled(message.withdrawal == .pending)
                        .accessibilityLabel("Cancel queued message")
                        .accessibilityHint("Withdraws only this message: \(message.text.prefix(160))")
                        .accessibilityIdentifier("coordinator-chat-outgoing-cancel-\(message.id)")
                }
            }
            if case let .failed(reason) = message.withdrawal {
                Text(reason)
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var statusText: String {
        switch message.withdrawal {
        case .pending: "Cancelling — waiting for confirmation"
        case .deliveryStarted: "Delivery has started — checking receipt"
        default: queuedLabel
        }
    }

    private var buttonTitle: String {
        switch message.withdrawal {
        case .pending: "Cancelling…"
        case .failed: "Retry Cancel"
        default: "Cancel"
        }
    }
}
