import SwiftUI

// MARK: - Snapshot

/// One agent in the background-agents popover, derived from the engine's
/// `agent` conversation items. The app keeps no agent bookkeeping of its own.
struct CoordinatorChatBackgroundAgentEntry: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let status: CoordinatorChatAgentStatus
    let launchMode: CoordinatorChatAgentLaunchMode
    let startedTsMs: UInt64
    let endedTsMs: UInt64?
    let durationMs: UInt64?
    let latestActivity: String?
    /// Durable chat identity of the agent item, for thread pills.
    var itemUid: String? = nil

    var isRunning: Bool { status == .running }

    var startedAt: Date { Date(timeIntervalSince1970: Double(startedTsMs) / 1_000) }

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
        let text = CoordinatorChatAgentItem.formatDuration(seconds: seconds)
        return isRunning ? "\(text) elapsed" : "took \(text)"
    }

    /// "running · started 3:04 PM · 3m 5s elapsed".
    func detailLine(now: Date) -> String {
        let started = FriendlyDate.format(startedAt, now: now)
        return "\(status.rawValue) · started \(started) · \(durationLabel(now: now))"
    }

    /// Text lines of the popover row, top to bottom: name, status/timing, an
    /// optional launch-mode note, and the latest activity when known.
    func rowTexts(now: Date) -> [String] {
        var texts = [name, detailLine(now: now)]
        if launchMode == .unknown { texts.append("Launch mode unavailable") }
        if let latestActivity { texts.append(latestActivity) }
        return texts
    }

    var rowIdentifier: String { "coordinator-chat-background-agent-\(id)" }

    var statusIcon: String {
        switch status {
        case .running: "arrow.triangle.2.circlepath"
        case .completed: "checkmark.circle.fill"
        case .failed: "xmark.octagon.fill"
        case .stopped: "stop.circle"
        case .unknown: "questionmark.circle"
        }
    }

    var accessibilityLabel: String {
        var parts = [name, status.rawValue]
        if let activity = latestActivity { parts.append(activity) }
        return parts.joined(separator: ", ")
    }
}

/// Running background agents plus the ones that finished recently.
struct CoordinatorChatBackgroundAgentsSnapshot: Equatable, Sendable {
    /// Finished agents stay listed (dimmed) for this long.
    static let recentWindowMs: UInt64 = 30 * 60 * 1_000

    let running: [CoordinatorChatBackgroundAgentEntry]
    let recent: [CoordinatorChatBackgroundAgentEntry]

    var isEmpty: Bool { running.isEmpty && recent.isEmpty }

    /// Lists the agents the status row counts (`isBackgroundListed`).
    static func make(
        items: [CoordinatorChatItem],
        nowMs: UInt64,
        itemUid: (String) -> String? = { _ in nil }
    ) -> Self {
        var running: [CoordinatorChatBackgroundAgentEntry] = []
        var recent: [CoordinatorChatBackgroundAgentEntry] = []
        for item in items {
            guard let agent = item.agent else { continue }
            guard agent.isBackgroundListed else { continue }
            let isFinished: Bool
            switch agent.status {
            case .running: isFinished = false
            case .completed, .failed, .stopped: isFinished = true
            case .unknown: continue
            }
            // Without an end time there is no way to tell how recent a finish was.
            if isFinished, !(agent.endedTsMs.map { nowMs <= $0 + recentWindowMs } ?? false) { continue }
            let entry = CoordinatorChatBackgroundAgentEntry(
                id: agent.sessionId,
                name: agent.name,
                status: agent.status,
                launchMode: agent.launchMode,
                startedTsMs: item.tsMs,
                endedTsMs: agent.endedTsMs,
                durationMs: agent.durationMs,
                latestActivity: agent.latestActivity
                    ?? CoordinatorChatAgentItem.latestToolTitle(
                        in: CoordinatorChatAgentItem.descendants(of: item, in: items)
                    ),
                itemUid: itemUid(item.id)
            )
            if isFinished { recent.append(entry) } else { running.append(entry) }
        }
        running.sort { $0.startedTsMs < $1.startedTsMs }
        recent.sort { ($0.endedTsMs ?? 0) > ($1.endedTsMs ?? 0) }
        return Self(running: running, recent: recent)
    }
}

extension CoordinatorChatModel {
    func backgroundAgentsSnapshot(now: Date = .now) -> CoordinatorChatBackgroundAgentsSnapshot {
        // Without a generation there is no durable id to tag or badge.
        let hasGeneration = !(generation ?? "").isEmpty
        return .make(
            items: items,
            nowMs: UInt64(max(0, now.timeIntervalSince1970 * 1_000)),
            itemUid: { hasGeneration ? liveItemUid(forItemId: $0) : nil }
        )
    }
}

// MARK: - Popover

/// Live popover content for the status row's "N background agents running"
/// control. Reads the model on every tick so rows update while it is open.
struct CoordinatorChatBackgroundAgentsPopover: View {
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollowControl
    @ObservedObject var model: CoordinatorChatModel

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            CoordinatorChatBackgroundAgentsList(
                snapshot: model.backgroundAgentsSnapshot(now: context.date),
                now: context.date,
                badgesFor: { uid in model.threadBadges(forItemUid: uid) },
                onSelectThread: { threadId in
                    if let tailFollowControl {
                        model.selectThreadFilter(
                            threadId,
                            unfilteredSnapshot: tailFollowControl.captureScrollSnapshot()
                        )
                    } else {
                        model.selectThreadFilter(threadId)
                    }
                }
            )
        }
    }
}

struct CoordinatorChatBackgroundAgentsList: View {
    static let emptyText = "No background agents running"
    static let recentHeading = "Finished in the last 30 minutes"

    /// What the list shows, derived once so the view and its tests agree.
    struct Content: Equatable {
        struct Row: Equatable {
            let identifier: String
            let texts: [String]
            let isDimmed: Bool
        }

        /// True when no agent is running (the empty-state text is shown).
        let showsEmptyText: Bool
        let runningRows: [Row]
        /// Nil when no agent finished recently.
        let recentHeading: String?
        let recentRows: [Row]
    }

    static func content(snapshot: CoordinatorChatBackgroundAgentsSnapshot, now: Date) -> Content {
        func row(_ entry: CoordinatorChatBackgroundAgentEntry, dimmed: Bool) -> Content.Row {
            .init(identifier: entry.rowIdentifier, texts: entry.rowTexts(now: now), isDimmed: dimmed)
        }
        return Content(
            showsEmptyText: snapshot.running.isEmpty,
            runningRows: snapshot.running.map { row($0, dimmed: false) },
            recentHeading: snapshot.recent.isEmpty ? nil : recentHeading,
            recentRows: snapshot.recent.map { row($0, dimmed: true) }
        )
    }

    let snapshot: CoordinatorChatBackgroundAgentsSnapshot
    let now: Date
    var badgesFor: (String) -> [CoordinatorChatThreadBadge] = { _ in [] }
    var onSelectThread: (String) -> Void = { _ in }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                if snapshot.running.isEmpty {
                    Text(Self.emptyText)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityIdentifier("coordinator-chat-background-agents-empty")
                }
                ForEach(Array(snapshot.running.enumerated()), id: \.element.id) { index, entry in
                    if index > 0 { Divider() }
                    CoordinatorChatBackgroundAgentRowView(
                        entry: entry,
                        now: now,
                        isDimmed: false,
                        badges: entry.itemUid.map(badgesFor) ?? [],
                        onSelectThread: onSelectThread
                    )
                }
                if !snapshot.recent.isEmpty {
                    if !snapshot.running.isEmpty { Divider() }
                    Text(Self.recentHeading)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 12)
                        .padding(.top, 10)
                        .padding(.bottom, 2)
                    ForEach(Array(snapshot.recent.enumerated()), id: \.element.id) { index, entry in
                        if index > 0 { Divider() }
                        CoordinatorChatBackgroundAgentRowView(
                            entry: entry,
                            now: now,
                            isDimmed: true,
                            badges: entry.itemUid.map(badgesFor) ?? [],
                            onSelectThread: onSelectThread
                        )
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(minWidth: 320, maxWidth: 400, maxHeight: 420)
        .fixedSize(horizontal: false, vertical: true)
        .padding(4)
        .accessibilityIdentifier("coordinator-chat-background-agents-popover")
    }
}

struct CoordinatorChatBackgroundAgentRowView: View {
    let entry: CoordinatorChatBackgroundAgentEntry
    let now: Date
    let isDimmed: Bool
    var badges: [CoordinatorChatThreadBadge] = []
    var onSelectThread: (String) -> Void = { _ in }

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: entry.statusIcon)
                .font(.callout)
                .foregroundStyle(iconColor)
                .frame(width: 18)
            VStack(alignment: .leading, spacing: 3) {
                Text(entry.name)
                    .font(.callout.weight(.medium))
                    .lineLimit(2)
                Text(entry.detailLine(now: now))
                    .help(FriendlyDate.absolute(entry.startedAt))
                    .font(.caption)
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
                if entry.launchMode == .unknown {
                    Text(entry.rowTexts(now: now)[2])
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                if let activity = entry.latestActivity {
                    Text(activity)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
                CoordinatorChatThreadBadgeStrip(
                    badges: badges,
                    onSelect: onSelectThread
                )
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .opacity(isDimmed ? 0.6 : 1)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(entry.accessibilityLabel)
        .accessibilityIdentifier(entry.rowIdentifier)
    }

    private var iconColor: Color {
        switch entry.status {
        case .running: .accentColor
        case .completed: .green
        case .failed: .red
        case .stopped, .unknown: .secondary
        }
    }
}

// MARK: - Status row control

/// The clickable "N background agents running" text. Shows a pointing-hand
/// cursor and a hover highlight, and opens the popover anchored to itself.
struct CoordinatorChatRunningAgentsButton: View {
    @ObservedObject var model: CoordinatorChatModel
    /// The status row's running-agents text; nil when nothing is running.
    let label: String?
    @State private var isPresented = false
    @State private var isHovering = false

    /// While the popover is open the anchor stays put even if the last agent
    /// finishes, so the empty state is shown instead of the popover vanishing.
    private var displayLabel: String? {
        Self.displayLabel(label: label, isPresented: isPresented)
    }

    static func displayLabel(label: String?, isPresented: Bool) -> String? {
        label ?? (isPresented ? CoordinatorChatBackgroundAgentsList.emptyText : nil)
    }

    var body: some View {
        if let displayLabel {
            button(displayLabel)
        }
    }

    private func button(_ label: String) -> some View {
        Button {
            isPresented.toggle()
        } label: {
            Text("· \(label)")
                .font(.caption)
                .foregroundStyle(isHovering || isPresented ? Color.primary : Color.secondary)
                .lineLimit(1)
                .padding(.horizontal, 4)
                .padding(.vertical, 1)
                .background(
                    RoundedRectangle(cornerRadius: 4)
                        .fill(Color.primary.opacity(isHovering || isPresented ? 0.08 : 0))
                )
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { isHovering = $0 }
        .pointerStyle(.link)
        .help("Show what the background agents are doing")
        .accessibilityLabel("\(label). Show details")
        .accessibilityHint("Opens a list of the background agents")
        .accessibilityIdentifier("coordinator-chat-running-agents")
        .popover(isPresented: $isPresented, arrowEdge: .top) {
            CoordinatorChatBackgroundAgentsPopover(model: model)
        }
    }
}
