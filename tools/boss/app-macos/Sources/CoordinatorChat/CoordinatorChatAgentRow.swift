import SwiftUI

enum CoordinatorChatAgentStatus: String, Equatable, Sendable {
    case running, completed, failed, stopped, unknown
}

struct CoordinatorChatAgentItem: Equatable, Sendable {
    let sessionId: String
    let name: String
    let status: CoordinatorChatAgentStatus
    let parentSessionId: String?
    let endedTsMs: UInt64?
    let latestActivity: String?

    /// Old journals have parent tool ids but no native completion events.
    /// A successful async launch is not proof that the agent finished.
    static func legacy(_ tool: CoordinatorChatToolCallItem) -> Self? {
        guard tool.toolName == "Agent" || tool.toolName == "Task" else { return nil }
        let input = tool.input?.data(using: .utf8)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
        let background = input?["run_in_background"] as? Bool == true
        let status: CoordinatorChatAgentStatus = if background || input == nil {
            tool.status == .failed ? .failed : .unknown
        } else {
            switch tool.status {
            case .completed: .completed
            case .failed: .failed
            case .pending, .inProgress: .running
            case .unknown: .unknown
            }
        }
        return Self(sessionId: tool.toolCallId, name: tool.title, status: status,
                    parentSessionId: tool.parentToolCallId, endedTsMs: nil, latestActivity: nil)
    }
}

extension CoordinatorChatItem {
    var agent: CoordinatorChatAgentItem? {
        switch kind {
        case let .agent(agent): agent
        case let .toolCall(tool): CoordinatorChatAgentItem.legacy(tool)
        default: nil
        }
    }

    var owningAgentId: String? {
        switch kind {
        case let .toolCall(tool): tool.agentSessionId ?? tool.parentToolCallId
        case let .agent(agent): agent.parentSessionId
        default: nil
        }
    }
}

extension CoordinatorChatModel {
    var runningAgentCount: Int {
        items.filter { $0.agent?.status == .running }.count
    }

    func agentDescendants(of item: CoordinatorChatItem) -> [CoordinatorChatItem] {
        CoordinatorChatAgentItem.descendants(of: item, in: items)
    }
}

extension CoordinatorChatAgentItem {
    static func descendants(of item: CoordinatorChatItem, in items: [CoordinatorChatItem]) -> [CoordinatorChatItem] {
        guard let agent = item.agent else { return [] }
        var owners: Set<String> = [agent.sessionId]
        var result: [CoordinatorChatItem] = []
        for candidate in items where candidate.id != item.id {
            guard let owner = candidate.owningAgentId, owners.contains(owner) else { continue }
            result.append(candidate)
            if let child = candidate.agent { owners.insert(child.sessionId) }
        }
        return result
    }
}

struct CoordinatorChatAgentRow: View {
    let item: CoordinatorChatItem
    let agent: CoordinatorChatAgentItem
    let items: [CoordinatorChatItem]
    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var expanded = false

    private var children: [CoordinatorChatItem] {
        items.filter { $0.owningAgentId == agent.sessionId }
    }

    private var toolCount: Int {
        items.filter { if case .toolCall = $0.kind { return $0.agent == nil }; return false }.count
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { expanded.toggle() } label: {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: expanded ? "chevron.down" : "chevron.right")
                        .font(.caption2)
                    Image(systemName: "person.crop.rectangle.stack")
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Agent").font(.caption.weight(.semibold))
                        Text(agent.name).font(.callout).lineLimit(2)
                        if agent.status == .running {
                            TimelineView(.periodic(from: .now, by: 1)) { context in
                                statusLine(at: context.date)
                            }
                        } else {
                            statusLine(at: .now)
                        }
                        if let activity = agent.latestActivity ?? latestToolTitle {
                            Text(activity).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        }
                    }
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("coordinator-chat-agent-\(agent.sessionId)")
            if expanded {
                if case let .toolCall(tool) = item.kind {
                    CoordinatorChatToolDetails(model: CoordinatorChatToolPresentation(tool))
                        .padding(.leading, 18)
                }
                ForEach(children) { child in
                    if let nested = child.agent {
                        // Type erasure bounds recursive SwiftUI view inference.
                        AnyView(CoordinatorChatAgentRow(
                            item: child, agent: nested,
                            items: CoordinatorChatAgentItem.descendants(of: child, in: items)
                        ))
                    } else if case let .toolCall(tool) = child.kind {
                        CoordinatorChatToolRow(tool: tool, isNested: false)
                    }
                }
                .padding(.leading, 18)
            }
        }
        .onAppear { if startsExpanded { expanded = true } }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
    }

    private func statusLine(at date: Date) -> some View {
        Text("\(agent.status.rawValue) · \(elapsed(at: date)) · \(toolCount) tool call\(toolCount == 1 ? "" : "s")")
            .font(.caption).monospacedDigit().foregroundStyle(.secondary)
    }

    private var latestToolTitle: String? {
        guard let latest = items.filter({ if case .toolCall = $0.kind { return true }; return false }).max(by: { $0.updatedSeq < $1.updatedSeq }),
              case let .toolCall(tool) = latest.kind else { return nil }
        return "\(tool.title) · \(tool.status.displayLabel)"
    }

    private func elapsed(at now: Date) -> String {
        guard agent.status == .running || agent.endedTsMs != nil else { return "duration unavailable" }
        let end = agent.endedTsMs.map { Double($0) / 1_000 } ?? now.timeIntervalSince1970
        let seconds = max(0, Int(end - Double(item.tsMs) / 1_000))
        return seconds < 60 ? "\(seconds)s" : "\(seconds / 60)m \(seconds % 60)s"
    }
}
