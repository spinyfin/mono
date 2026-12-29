import BossClientProtocol
import BossFriendlyDate
import SwiftUI

/// Running-agent counts from the engine's `ConversationState`.
/// Unset counts from an older engine default to 0 (no made-up count).
struct ChatRunningAgentsSummary: Equatable, Sendable {
    let backgroundCount: Int
    let unknownCount: Int

    init(state: Boss_Client_V1_ConversationState) {
        self.backgroundCount = state.hasRunningBackgroundAgentCount
            ? Int(state.runningBackgroundAgentCount) : 0
        self.unknownCount = state.hasRunningUnknownAgentCount
            ? Int(state.runningUnknownAgentCount) : 0
    }

    init(backgroundCount: Int, unknownCount: Int) {
        self.backgroundCount = backgroundCount
        self.unknownCount = unknownCount
    }

    /// Mirrors Mac's `CoordinatorChatStatusSummary.runningAgentsLabel`.
    /// Nil when nothing is running.
    var label: String? {
        var labels: [String] = []
        if backgroundCount > 0 {
            labels.append("\(backgroundCount) background agent\(backgroundCount == 1 ? "" : "s") running")
        }
        if unknownCount > 0 {
            let other = backgroundCount > 0 ? "other " : ""
            labels.append("\(unknownCount) \(other)agent\(unknownCount == 1 ? "" : "s") running")
        }
        return labels.isEmpty ? nil : labels.joined(separator: " · ")
    }
}

/// One agent in the background-agents sheet, mirroring Mac's
/// `CoordinatorChatBackgroundAgentEntry`.
struct ChatBackgroundAgentEntry: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let status: ChatActivityStatus
    let launchMode: ChatAgentLaunchMode
    let startedTsMs: UInt64
    let endedTsMs: UInt64?
    let durationMs: UInt64?
    let latestActivity: String?

    var isRunning: Bool { status == .running }

    var startedAt: Date { Date(timeIntervalSince1970: Double(startedTsMs) / 1_000) }

    /// "45s" / "3m 5s". Matches Mac's `CoordinatorChatAgentItem.formatDuration`.
    static func formatDuration(seconds: UInt64) -> String {
        seconds < 60 ? "\(seconds)s" : "\(seconds / 60)m \(seconds % 60)s"
    }

    /// Elapsed time while running, total time once finished; nil when the
    /// engine reported neither an end nor a duration.
    func elapsedSeconds(now: Date) -> UInt64? {
        if let durationMs { return durationMs / 1_000 }
        let end: Double
        if let endedTsMs {
            end = Double(endedTsMs) / 1_000
        } else if isRunning {
            end = now.timeIntervalSince1970
        } else {
            return nil
        }
        return UInt64(max(0, end - Double(startedTsMs) / 1_000))
    }

    /// "3m 5s elapsed" / "took 12s" / "duration unavailable".
    func durationLabel(now: Date) -> String {
        guard let seconds = elapsedSeconds(now: now) else { return "duration unavailable" }
        let text = Self.formatDuration(seconds: seconds)
        return isRunning ? "\(text) elapsed" : "took \(text)"
    }

    /// "running · started 3:04 PM · 3m 5s elapsed".
    func detailLine(now: Date) -> String {
        let statusText = status.rawLabel
        if startedTsMs > 0 {
            let started = FriendlyDate.format(startedAt, now: now)
            return "\(statusText) · started \(started) · \(durationLabel(now: now))"
        }
        return "\(statusText) · \(durationLabel(now: now))"
    }

    var accessibilityLabel: String {
        var parts = [name, status.rawLabel]
        if let activity = latestActivity { parts.append(activity) }
        return parts.joined(separator: ", ")
    }
}

/// Running background agents plus the ones that finished recently, mirroring
/// Mac's `CoordinatorChatBackgroundAgentsSnapshot`.
struct ChatBackgroundAgentsSnapshot: Equatable, Sendable {
    /// Finished agents stay listed (dimmed) for this long.
    static let recentWindowMs: UInt64 = 30 * 60 * 1_000

    let running: [ChatBackgroundAgentEntry]
    let recent: [ChatBackgroundAgentEntry]

    var isEmpty: Bool { running.isEmpty && recent.isEmpty }

    /// Prefer the engine's independent roster. Older engines fall back to loaded items.
    /// Missing entries remain visible as a count instead of an incorrect empty state.
    static func make(items: [Boss_Client_V1_ChatItem], state: Boss_Client_V1_ConversationState,
                     nowMs: UInt64) -> (snapshot: Self, missingRunning: Int, missingRecent: Int) {
        let snapshot = make(items: state.hasAgentRoster ? state.agentRoster.items : items, nowMs: nowMs)
        let summary = ChatRunningAgentsSummary(state: state)
        let missing = max(Int(state.agentRoster.omittedRunningCount),
                          summary.backgroundCount + summary.unknownCount - snapshot.running.count)
        return (snapshot, max(0, missing), Int(state.agentRoster.omittedRecentCount))
    }

    /// Lists agents using Mac's `isBackgroundListed` rule: background launches,
    /// plus agents whose launch mode is unknown while they are still running.
    static func make(items: [Boss_Client_V1_ChatItem], nowMs: UInt64) -> Self {
        var latestToolByAgent: [String: (seq: UInt64, label: String)] = [:]
        var parentBySession: [String: String] = [:]
        for item in items {
            guard case .activity(let activity) = item.body else { continue }
            if activity.kind == .agent, activity.hasSessionID, !activity.sessionID.isEmpty,
                activity.hasParentSessionID, !activity.parentSessionID.isEmpty
            {
                parentBySession[activity.sessionID] = activity.parentSessionID
            }
        }
        func recordTool(agentID: String, seq: UInt64, label: String) {
            var current: String? = agentID
            var visited: Set<String> = []
            while let id = current, visited.insert(id).inserted {
                if let existing = latestToolByAgent[id], existing.seq > seq {
                    // Keep the newer entry on this ancestor, still check higher ancestors.
                } else {
                    latestToolByAgent[id] = (seq, label)
                }
                current = parentBySession[id]
            }
        }
        for item in items {
            guard case .activity(let activity) = item.body, activity.kind == .toolCall else { continue }
            let owner = activity.hasAgentSessionID && !activity.agentSessionID.isEmpty
                ? activity.agentSessionID
                : (activity.hasParentItemID && !activity.parentItemID.isEmpty ? activity.parentItemID : nil)
            guard let owner else { continue }
            let name = activity.title.isEmpty ? "Tool call" : activity.title
            let status = ChatActivityStatus(activity.status).label
            recordTool(agentID: owner, seq: item.updatedSeq, label: "\(name) · \(status)")
        }

        var running: [ChatBackgroundAgentEntry] = []
        var recent: [ChatBackgroundAgentEntry] = []
        for item in items {
            guard case .activity(let activity) = item.body, activity.kind == .agent else { continue }
            guard activity.hasSessionID, !activity.sessionID.isEmpty else { continue }
            let status = ChatActivityStatus(activity.status)
            let launchMode = ChatAgentLaunchMode(activity)
            let isBackgroundListed =
                launchMode == .background || (launchMode == .unknown && status == .running)
            guard isBackgroundListed else { continue }
            let isFinished: Bool
            switch status {
            case .running: isFinished = false
            case .completed, .failed, .stopped: isFinished = true
            case .pending, .unknown: continue
            }
            let endedTsMs = activity.hasEndedTsMs ? activity.endedTsMs : nil
            // Without an end time there is no way to tell how recent a finish was.
            if isFinished, !(endedTsMs.map { nowMs <= $0 + recentWindowMs } ?? false) { continue }
            let durationMs = activity.hasDurationMs ? activity.durationMs : nil
            let latest = !activity.text.isEmpty ? activity.text : latestToolByAgent[activity.sessionID]?.label
            let entry = ChatBackgroundAgentEntry(
                id: activity.sessionID,
                name: activity.title.isEmpty ? "Subagent" : activity.title,
                status: status,
                launchMode: launchMode,
                startedTsMs: item.timestampMs,
                endedTsMs: endedTsMs,
                durationMs: durationMs,
                latestActivity: latest
            )
            if isFinished { recent.append(entry) } else { running.append(entry) }
        }
        running.sort { $0.startedTsMs < $1.startedTsMs }
        recent.sort { ($0.endedTsMs ?? 0) > ($1.endedTsMs ?? 0) }
        return Self(running: running, recent: recent)
    }
}

/// Compact pill button below the chat header row showing how many background
/// agents are running. Hidden at zero unless its sheet is already open.
struct ChatRunningAgentsButton: View {
    let summary: ChatRunningAgentsSummary
    @Binding var isPresented: Bool

    private var label: String? {
        summary.label ?? (isPresented ? ChatBackgroundAgentsSheet.emptyText : nil)
    }

    var body: some View {
        if let label {
            Button {
                isPresented = true
            } label: {
                HStack(spacing: 5) {
                    if summary.backgroundCount + summary.unknownCount > 0 {
                        Image(systemName: "arrow.triangle.2.circlepath")
                            .font(.caption2.weight(.semibold))
                    }
                    Text(label)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.tertiary)
                }
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(.quaternary.opacity(0.7), in: .capsule)
                .contentShape(.capsule)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("\(label). Show details")
            .accessibilityHint("Opens a list of the background agents")
            .accessibilityIdentifier("chat-running-agents")
        }
    }
}

/// Sheet listing running background agents and those finished in the last 30 minutes.
struct ChatBackgroundAgentsSheet: View {
    static let emptyText = "No background agents running"
    static let recentHeading = "Finished in the last 30 minutes"

    let items: [Boss_Client_V1_ChatItem]
    var state = Boss_Client_V1_ConversationState()
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                let nowMs = UInt64(max(0, context.date.timeIntervalSince1970 * 1_000))
                let result = ChatBackgroundAgentsSnapshot.make(items: items, state: state, nowMs: nowMs)
                let snapshot = result.snapshot
                List {
                    Section {
                        if snapshot.running.isEmpty && result.missingRunning == 0 {
                            Text(Self.emptyText)
                                .font(.callout)
                                .foregroundStyle(.secondary)
                                .accessibilityIdentifier("chat-background-agents-empty")
                        } else {
                            ForEach(snapshot.running) { entry in
                                ChatBackgroundAgentListRow(entry: entry, now: context.date, isDimmed: false)
                            }
                        }
                    }
                    if result.missingRunning > 0 {
                        Text("Details unavailable for \(result.missingRunning) running agent\(result.missingRunning == 1 ? "" : "s")")
                            .foregroundStyle(.secondary)
                    }
                    if result.missingRecent > 0 {
                        Text("Details unavailable for \(result.missingRecent) recently finished agent\(result.missingRecent == 1 ? "" : "s")")
                            .foregroundStyle(.secondary)
                    }
                    if !snapshot.recent.isEmpty {
                        Section(Self.recentHeading) {
                            ForEach(snapshot.recent) { entry in
                                ChatBackgroundAgentListRow(entry: entry, now: context.date, isDimmed: true)
                            }
                        }
                    }
                }
                #if os(iOS)
                .listStyle(.insetGrouped)
                #endif
            }
            .navigationTitle("Background agents")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        .accessibilityIdentifier("chat-background-agents-sheet")
    }
}

private struct ChatBackgroundAgentListRow: View {
    let entry: ChatBackgroundAgentEntry
    let now: Date
    let isDimmed: Bool

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: statusIcon)
                .font(.body)
                .foregroundStyle(iconColor)
                .frame(width: 20)
            VStack(alignment: .leading, spacing: 3) {
                Text(entry.name)
                    .font(.body.weight(.medium))
                    .lineLimit(2)
                Text(entry.detailLine(now: now))
                    .font(.caption)
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
                if let activity = entry.latestActivity {
                    Text(activity)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }
        }
        .padding(.vertical, 2)
        .opacity(isDimmed ? 0.6 : 1)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(entry.accessibilityLabel)
        .accessibilityIdentifier("chat-background-agent-\(entry.id)")
    }

    private var statusIcon: String {
        switch entry.status {
        case .running: "arrow.triangle.2.circlepath"
        case .completed: "checkmark.circle.fill"
        case .failed: "xmark.octagon.fill"
        case .stopped: "stop.circle"
        case .pending: "clock"
        case .unknown: "questionmark.circle"
        }
    }

    private var iconColor: Color {
        switch entry.status {
        case .running: .accentColor
        case .completed: .green
        case .failed: .red
        case .stopped, .pending, .unknown: .secondary
        }
    }
}
