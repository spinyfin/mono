import SwiftUI

/// One clickable thread pill on a chat row or background-agent popover entry.
struct CoordinatorChatThreadBadge: Identifiable, Equatable, Sendable {
    let id: String
    let title: String
    var isSelected = false
    var isArchived = false
}

/// Compact M:N thread pills, plus an optional "Show in full chat" jump when
/// a filter is already active.
struct CoordinatorChatThreadBadgeStrip: View {
    let badges: [CoordinatorChatThreadBadge]
    var showsJumpToFullChat = false
    var onSelect: (String) -> Void = { _ in }
    var onShowInFullChat: () -> Void = {}

    var body: some View {
        if !badges.isEmpty || showsJumpToFullChat {
            HStack(alignment: .center, spacing: 6) {
                if !badges.isEmpty {
                    Image(systemName: "tag")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(.secondary)
                    ForEach(badges) { badge in
                        Button {
                            onSelect(badge.id)
                        } label: {
                            Text(badge.title)
                                .font(.system(size: 10, weight: .medium))
                                .lineLimit(1)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(
                                    Capsule().fill(
                                        badge.isSelected
                                            ? Color.accentColor.opacity(0.22)
                                            : Color.secondary.opacity(0.14)
                                    )
                                )
                                .foregroundStyle(badge.isSelected ? Color.accentColor : Color.secondary)
                                .overlay(
                                    Capsule().stroke(
                                        badge.isArchived
                                            ? Color.secondary.opacity(0.35)
                                            : Color.clear,
                                        lineWidth: 0.75
                                    )
                                )
                        }
                        .buttonStyle(.plain)
                        .help(badge.isSelected ? "Show all messages" : "Filter chat to \(badge.title)")
                        .accessibilityIdentifier("coordinator-chat-thread-badge-\(badge.id)")
                    }
                }
                if showsJumpToFullChat {
                    Button(action: onShowInFullChat) {
                        Text("Show in full chat")
                            .font(.system(size: 10, weight: .medium))
                            .foregroundStyle(Color.accentColor)
                    }
                    .buttonStyle(.plain)
                    .help("Clear the thread filter and jump to this message")
                    .accessibilityIdentifier("coordinator-chat-show-in-full-chat")
                }
                Spacer(minLength: 0)
            }
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("coordinator-chat-thread-badges")
        }
    }
}

/// Adds the badge strip below a tool, agent, thought or permission row while a
/// thread filter is active. Unfiltered activity rows are left as they are.
struct CoordinatorChatThreadJumpStrip: ViewModifier {
    let badges: [CoordinatorChatThreadBadge]
    let showsJumpToFullChat: Bool
    let onSelectThread: (String) -> Void
    let onShowInFullChat: () -> Void

    func body(content: Content) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            content
            if showsJumpToFullChat {
                CoordinatorChatThreadBadgeStrip(
                    badges: badges,
                    showsJumpToFullChat: true,
                    onSelect: onSelectThread,
                    onShowInFullChat: onShowInFullChat
                )
            }
        }
    }
}
