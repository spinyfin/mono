import AppKit
import SwiftUI

// Controls shared by the coordinator chat and the worker conversation pane.

/// The bordered message box: the text view with its placeholder.
struct CoordinatorChatComposerField: View {
    @Binding var text: String
    /// Passed in rather than read from `text`, so a caller whose draft is
    /// observed separately from the binding still hides it on time.
    let showsPlaceholder: Bool
    let placeholder: String
    var placeholderLineLimit: Int? = nil
    let onSend: () -> Void
    let onStop: () -> Bool
    var onImages: (NSPasteboard) -> Void = { _ in }
    var onEditorTextChange: ((String, Bool) -> Void)? = nil
    var accessibilityIdentifier = "coordinator-chat-composer"
    var accessibilityLabel = "Message the coordinator"

    var body: some View {
        ZStack(alignment: .topLeading) {
            CoordinatorChatComposerTextView(
                text: $text,
                onSend: onSend,
                onStop: onStop,
                onImages: onImages,
                onEditorTextChange: onEditorTextChange,
                accessibilityIdentifier: accessibilityIdentifier,
                accessibilityLabel: accessibilityLabel
            )
            if showsPlaceholder {
                Text(placeholder)
                    .font(.system(size: 13))
                    .foregroundStyle(.tertiary)
                    .lineLimit(placeholderLineLimit)
                    .padding(.horizontal, CoordinatorChatComposerTextView.horizontalInset + 5)
                    .padding(.vertical, CoordinatorChatComposerTextView.verticalInset)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
            }
        }
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color(nsColor: .controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Color.secondary.opacity(0.25), lineWidth: 1)
        )
    }
}

struct CoordinatorChatSendButton: View {
    let iconSize: CGFloat
    let isEnabled: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: "arrow.up.circle.fill")
                .font(.system(size: iconSize))
        }
        .buttonStyle(.plain)
        .foregroundStyle(isEnabled ? Color.accentColor : Color.secondary.opacity(0.5))
        .disabled(!isEnabled)
        .accessibilityLabel("Send")
    }
}

/// Floats over a transcript the reader has scrolled away from the tail of.
struct CoordinatorChatJumpToLatestButton: View {
    let labelPadding: CGSize
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Label("Jump to latest", systemImage: "arrow.down.to.line")
                .font(.caption.weight(.medium))
                .padding(.horizontal, labelPadding.width)
                .padding(.vertical, labelPadding.height)
        }
        .buttonStyle(.borderedProminent)
        .controlSize(.small)
        .compositorShadow(opacity: 0.18, radius: 4, y: 2, cornerRadius: 6)
    }
}
