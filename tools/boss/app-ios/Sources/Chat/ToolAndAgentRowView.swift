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

/// A background subagent: its name and the latest thing it did.
struct ChatAgentRowView: View {
    let agent: Boss_Client_V1_ChatActivity
    @State private var expanded = false

    var body: some View {
        let status = ChatActivityStatus(agent.status)
        Button {
            expanded.toggle()
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                ChatStatusIcon(status: status)
                VStack(alignment: .leading, spacing: 2) {
                    Label(agent.title.isEmpty ? "Subagent" : agent.title, systemImage: "person.2")
                        .lineLimit(1)
                    if !agent.text.isEmpty {
                        Text(agent.text)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(expanded ? nil : 1)
                    }
                }
                Spacer(minLength: 0)
                Text(status.label)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            .font(.footnote)
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
    }
}

struct ChatNoticeRowView: View {
    let notice: Boss_Client_V1_ChatActivity

    var body: some View {
        Label {
            Text(notice.text.isEmpty ? heading : "\(heading): \(notice.text)")
        } icon: {
            Image(systemName: isProblem ? "exclamationmark.triangle" : "info.circle")
        }
        .font(.caption)
        .foregroundStyle(isProblem ? Color.red : Color.secondary)
    }

    private var isProblem: Bool {
        notice.title == "Error" || notice.title == "LoginRequired"
    }

    private var heading: String {
        switch notice.title {
        case "SessionStarted": "Session started"
        case "Compaction": "Context compacted"
        case "Error": "Error"
        case "LoginRequired": "Sign-in needed on the Mac"
        default: "Notice"
        }
    }
}
