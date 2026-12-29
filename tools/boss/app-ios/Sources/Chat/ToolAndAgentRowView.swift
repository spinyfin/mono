import BossClientProtocol
import SwiftUI

extension ChatActivityStatus {
    var symbol: String {
        switch self {
        case .pending: "clock"
        case .running: "arrow.triangle.2.circlepath"
        case .completed: "checkmark.circle"
        case .failed: "xmark.circle"
        case .stopped: "stop.circle"
        case .unknown: "questionmark.circle"
        }
    }

    var tint: Color {
        switch self {
        case .failed: .red
        case .completed: .green
        default: .secondary
        }
    }
}

private struct ChatStatusIcon: View {
    let status: ChatActivityStatus

    var body: some View {
        Image(systemName: status.symbol)
            .foregroundStyle(status.tint)
            .accessibilityLabel(status.label)
    }
}

/// A tool call on one line, opening to its output and the calls made under it.
struct ChatToolRowView: View {
    /// Output past this is not worth laying out on a phone.
    private static let outputLimit = 4_000

    let tool: ChatToolRow
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                expanded.toggle()
            } label: {
                HStack(spacing: 6) {
                    ChatStatusIcon(status: ChatActivityStatus(tool.activity.status))
                    Text(tool.activity.title.isEmpty ? "Tool call" : tool.activity.title)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if !tool.children.isEmpty {
                        Text("\(tool.children.count)")
                            .font(.caption2)
                            .padding(.horizontal, 5)
                            .background(.quaternary, in: .capsule)
                    }
                    Spacer(minLength: 0)
                    Image(systemName: expanded ? "chevron.down" : "chevron.right")
                        .foregroundStyle(.tertiary)
                }
                .font(.footnote)
                .contentShape(.rect)
            }
            .buttonStyle(.plain)

            if expanded {
                VStack(alignment: .leading, spacing: 6) {
                    if !tool.activity.text.isEmpty {
                        Text(tool.activity.text.prefix(Self.outputLimit))
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    }
                    ForEach(tool.children) { child in
                        ChatToolRowView(tool: child)
                    }
                }
                .padding(.leading, 18)
            }
        }
    }
}

/// A subagent (or an unloaded agent-work group): collapsed by default,
/// showing its latest activity and listing its tool calls and nested agents
/// when opened.
struct ChatAgentRowView: View {
    let agent: ChatAgentRow
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var expanded = false

    private var hasDetails: Bool {
        !agent.children.isEmpty || !agent.activity.text.isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                expanded.toggle()
            } label: {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: agent.isUnloadedPlaceholder ? "person.crop.rectangle.stack" : agent.status.symbol)
                        .foregroundStyle(agent.isUnloadedPlaceholder ? Color.secondary : agent.status.tint)
                        .accessibilityLabel(agent.isUnloadedPlaceholder ? "Agent work" : agent.status.label)
                    VStack(alignment: .leading, spacing: 3) {
                        if let modeLabel = agent.modeLabel {
                            Text(modeLabel)
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Text(agent.displayName)
                            .font(agent.modeLabel == nil ? .footnote.weight(.semibold) : .footnote)
                            .lineLimit(expanded ? nil : 2)
                        if agent.status == .running && !agent.isUnloadedPlaceholder {
                            TimelineView(.periodic(from: .now, by: 1)) { context in
                                statusLine(now: context.date)
                            }
                        } else {
                            statusLine(now: .now)
                        }
                        if let activity = agent.latestActivity {
                            Text(activity)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(expanded ? nil : 1)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    if hasDetails {
                        Image(systemName: expanded ? "chevron.down" : "chevron.right")
                            .font(.caption)
                            .foregroundStyle(.tertiary)
                    }
                }
                .contentShape(.rect)
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("chat-agent-\(agent.sessionID ?? agent.id)")

            if expanded && !agent.children.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(agent.children) { child in
                        switch child {
                        case .tool(let tool):
                            ChatToolRowView(tool: tool)
                        case .agent(let nested):
                            // Type erasure bounds recursive SwiftUI view inference.
                            AnyView(ChatAgentRowView(agent: nested))
                        }
                    }
                }
                .padding(.leading, 18)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.4), in: .rect(cornerRadius: 10))
        .onAppear {
            if let sessionID = agent.sessionID, captureFlags.expandedAgentSessionIDs.contains(sessionID) {
                expanded = true
            }
        }
    }

    @ViewBuilder private func statusLine(now: Date) -> some View {
        let text = agent.statusText(now: now)
        if !text.isEmpty {
            Text(text)
                .font(.caption2)
                .monospacedDigit()
                .foregroundStyle(.secondary)
                .lineLimit(2)
        }
    }
}

struct ChatNoticeRowView: View {
    let notice: Boss_Client_V1_ChatActivity

    var body: some View {
        let kind = ChatNoticeKind(notice.title)
        Label {
            Text(notice.text.isEmpty ? kind.heading : "\(kind.heading): \(notice.text)")
        } icon: {
            Image(systemName: kind.isProblem ? "exclamationmark.triangle" : "info.circle")
        }
        .font(.caption)
        .foregroundStyle(kind.isProblem ? Color.red : Color.secondary)
    }
}
