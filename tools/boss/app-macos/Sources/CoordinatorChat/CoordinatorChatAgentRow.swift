import SwiftUI

enum CoordinatorChatAgentStatus: String, Equatable, Sendable {
    case running, completed, failed, stopped, unknown
}

enum CoordinatorChatAgentLaunchMode: String, Equatable, Sendable {
    case foreground, background, unknown
}

struct CoordinatorChatAgentItem: Equatable, Sendable {
    let sessionId: String
    let name: String
    let status: CoordinatorChatAgentStatus
    let parentSessionId: String?
    let endedTsMs: UInt64?
    let latestActivity: String?
    var launchMode: CoordinatorChatAgentLaunchMode = .unknown
    var durationMs: UInt64? = nil

    /// Nil when the launch mode is not known: there is nothing to tell the
    /// reader, so the agent's name heads its card instead.
    func modeLabel(coordinatorIsWaiting: Bool = false) -> String? {
        if coordinatorIsWaiting { return "Coordinator is waiting on this agent" }
        return switch launchMode {
        case .foreground: "Foreground agent"
        case .background: status == .running ? "Running in the background" : "Background agent"
        case .unknown: nil
        }
    }

    /// "running · 8m 4s · 3 tool calls". A count of zero is left out: it can
    /// also mean that the agent's tool calls never reached this conversation.
    func statusText(elapsed: String, toolCallCount: Int) -> String {
        var parts = [status.rawValue, elapsed]
        if toolCallCount > 0 {
            parts.append("\(toolCallCount) tool call\(toolCallCount == 1 ? "" : "s")")
        }
        return parts.joined(separator: " · ")
    }

    /// Old journals have parent tool ids but no native completion events.
    /// A successful async launch is not proof that the agent finished.
    static func legacy(_ tool: CoordinatorChatToolCallItem) -> Self? {
        guard tool.toolName == "Agent" || tool.toolName == "Task" else { return nil }
        let input = tool.input?.data(using: .utf8)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
        let mode: CoordinatorChatAgentLaunchMode = if let input {
            switch input["run_in_background"] {
            // Agents run in the background unless the caller opts out.
            case nil: .background
            case let background as Bool: background ? .background : .foreground
            default: .unknown
            }
        } else {
            .unknown
        }
        let status: CoordinatorChatAgentStatus = switch tool.status {
        case .failed: .failed
        case .completed: mode == .background || input == nil ? .unknown : .completed
        case .pending, .inProgress: input == nil ? .unknown : .running
        case .unknown: .unknown
        }
        return Self(sessionId: tool.toolCallId, name: tool.title, status: status,
                    parentSessionId: tool.parentToolCallId, endedTsMs: nil, latestActivity: nil, launchMode: mode)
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

    var waitingAgents: [CoordinatorChatAgentItem] {
        guard isConnected, connectionState.phase == .working || connectionState.phase == .waitingForPermission else { return [] }
        // Only children launched within the current turn can block that turn.
        let boundary = items.lastIndex { item in
            if case .turnBoundary = item.kind { return true }
            return false
        }
        let current = items.dropFirst(boundary.map { $0 + 1 } ?? 0)
        return current.compactMap(\.agent).filter {
            $0.status == .running && $0.launchMode == .foreground && $0.parentSessionId == nil
        }
    }

    var queuedMessageLabel: String {
        let base = "Queued — waiting for the coordinator to receive this message"
        let names = waitingAgents.map(\.name)
        return names.isEmpty ? base : "\(base) (waiting on agent: \(names.joined(separator: "; ")))"
    }

    var backgroundAgentCount: Int {
        items.compactMap(\.agent).filter { $0.isBackgroundListed && $0.status == .running && $0.launchMode == .background }.count
    }

    var unknownRunningAgentCount: Int {
        items.compactMap(\.agent).filter { $0.isBackgroundListed && $0.status == .running && $0.launchMode == .unknown }.count
    }

    func agentDescendants(of item: CoordinatorChatItem) -> [CoordinatorChatItem] {
        CoordinatorChatAgentItem.descendants(of: item, in: items)
    }
}

extension CoordinatorChatAgentItem {
    /// The single rule for which agents the status row counts and the
    /// background-agents popover lists: background launches, plus agents whose
    /// launch mode is unknown while they are still running.
    var isBackgroundListed: Bool {
        launchMode == .background || (launchMode == .unknown && status == .running)
    }

    /// "45s" / "3m 5s".
    static func formatDuration(seconds: UInt64) -> String {
        seconds < 60 ? "\(seconds)s" : "\(seconds / 60)m \(seconds % 60)s"
    }

    /// "<title> · <status>" for the most recently updated tool call in an
    /// agent's own items, or nil when it has not called a tool yet.
    static func latestToolTitle(in items: [CoordinatorChatItem]) -> String? {
        guard let latest = items.filter({ if case .toolCall = $0.kind { return true }; return false })
            .max(by: { $0.updatedSeq < $1.updatedSeq }),
            case let .toolCall(tool) = latest.kind else { return nil }
        return "\(tool.title) · \(tool.status.displayLabel)"
    }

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
    var coordinatorIsWaiting = false
    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @Environment(\.coordinatorChatAgentStatusClock) private var usesStatusClock
    @State private var expanded = false

    private var children: [CoordinatorChatItem] {
        items.filter { $0.owningAgentId == agent.sessionId }
    }

    private var toolCount: Int {
        items.filter { if case .toolCall = $0.kind { return $0.agent == nil }; return false }.count
    }

    var body: some View {
        let _ = AppIdleMeasurement.active?.work["chat_agent_body", default: 0] += 1
        VStack(alignment: .leading, spacing: 6) {
            FullRowDisclosureHeader(isExpanded: $expanded) {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "person.crop.rectangle.stack")
                    VStack(alignment: .leading, spacing: 4) {
                        let modeLabel = agent.modeLabel(coordinatorIsWaiting: coordinatorIsWaiting)
                        if let modeLabel {
                            HStack(spacing: 6) {
                                if coordinatorIsWaiting { ProgressView().controlSize(.mini) }
                                Text(modeLabel)
                                    .font(.caption.weight(.semibold))
                                    .lineLimit(1)
                                    .help(modeLabel)
                            }
                        }
                        Text(agent.name)
                            .font(modeLabel == nil ? .callout.weight(.semibold) : .callout)
                            .lineLimit(2, reservesSpace: true)
                        if agent.status == .running {
                            if usesStatusClock {
                                CoordinatorChatStatusClockLabel { date in
                                    statusLineText(at: date)
                                }
                            } else {
                                TimelineView(.periodic(from: .now, by: 1)) { context in
                                    statusLine(at: context.date)
                                }
                            }
                        } else {
                            statusLine(at: .now)
                        }
                        // Keep the card's height constant when the first tool
                        // starts and as command text and elapsed time change.
                        let activity = agent.latestActivity ?? latestToolTitle
                        Text(activity ?? " ")
                            .font(.caption).foregroundStyle(.secondary)
                            .lineLimit(1, reservesSpace: true)
                            .help(activity ?? "")
                            .accessibilityHidden(activity == nil)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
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
                        CoordinatorChatToolRow(
                            tool: tool, isNested: false,
                            startedAtMs: agent.status == .running ? child.tsMs : nil,
                            isListed: true
                        )
                    }
                }
                .padding(.leading, 18)
            }
        }
        .onAppear { if startsExpanded { expanded = true } }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
        .overlay(alignment: .leading) {
            if coordinatorIsWaiting {
                RoundedRectangle(cornerRadius: 2).fill(Color.accentColor).frame(width: 3)
            }
        }
    }

    private func statusLineText(at date: Date) -> String {
        agent.statusText(elapsed: elapsed(at: date), toolCallCount: toolCount)
    }

    private func statusLine(at date: Date) -> some View {
        Text(statusLineText(at: date))
            .font(.caption).monospacedDigit().foregroundStyle(.secondary)
            .lineLimit(1)
    }

    private var latestToolTitle: String? {
        CoordinatorChatAgentItem.latestToolTitle(in: items)
    }

    private func format(seconds: UInt64) -> String {
        CoordinatorChatAgentItem.formatDuration(seconds: seconds)
    }

    private func elapsed(at now: Date) -> String {
        if let duration = agent.durationMs {
            let seconds = duration / 1_000
            return format(seconds: seconds)
        }
        guard agent.status == .running || agent.endedTsMs != nil else { return "duration unavailable" }
        let end = agent.endedTsMs.map { Double($0) / 1_000 } ?? now.timeIntervalSince1970
        let seconds = UInt64(max(0, end - Double(item.tsMs) / 1_000))
        return format(seconds: seconds)
    }
}
