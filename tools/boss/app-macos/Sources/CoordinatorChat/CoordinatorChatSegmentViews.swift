import Observation
import SwiftUI

/// Per-agent observable state for live subagent cards so in-place progress and
/// nested tool updates refresh only realized on-screen agent rows without
/// forcing offscreen `LazyVStack` segments to re-evaluate or re-estimate heights.
@MainActor
@Observable
final class CoordinatorChatLiveAgentBox {
    var item: CoordinatorChatItem
    var agent: CoordinatorChatAgentItem
    var descendants: [CoordinatorChatItem]

    init(item: CoordinatorChatItem, agent: CoordinatorChatAgentItem, descendants: [CoordinatorChatItem]) {
        self.item = item
        self.agent = agent
        self.descendants = descendants
    }
}

/// Pre-resolved inputs for a single transcript row so `.equatable()` on lazy
/// segment containers can skip `LazyVStack` re-evaluation when unrelated model
/// state (background-agent progress, status row telemetry, pagination flags)
/// changes.
struct CoordinatorChatRenderedTimelineRow: Identifiable, Equatable {
    let entry: CoordinatorChatTimelineEntry
    let liveAgentBox: CoordinatorChatLiveAgentBox?
    let agentItems: [CoordinatorChatItem]
    let peerAgent: CoordinatorChatAgentItem?
    let coordinatorIsWaiting: Bool
    let generation: String?
    let permissionAnswer: CoordinatorChatPermissionAnswerState?
    let canAnswerPermission: Bool
    var threadBadges: [CoordinatorChatThreadBadge] = []
    var showsJumpToFullChat = false
    var isMessageExpanded: Bool? = nil

    var id: String { entry.id }

    static func == (lhs: Self, rhs: Self) -> Bool {
        if let lhsBox = lhs.liveAgentBox, let rhsBox = rhs.liveAgentBox {
            return lhs.entry.id == rhs.entry.id
                && lhsBox === rhsBox
                && lhs.coordinatorIsWaiting == rhs.coordinatorIsWaiting
                && lhs.generation == rhs.generation
                && lhs.threadBadges == rhs.threadBadges
                && lhs.showsJumpToFullChat == rhs.showsJumpToFullChat
                && lhs.isMessageExpanded == rhs.isMessageExpanded
        }
        guard lhs.entry == rhs.entry
            && lhs.liveAgentBox === rhs.liveAgentBox
            && lhs.agentItems == rhs.agentItems
            && lhs.peerAgent?.sessionId == rhs.peerAgent?.sessionId
            && lhs.peerAgent?.name == rhs.peerAgent?.name
            && lhs.coordinatorIsWaiting == rhs.coordinatorIsWaiting
            && lhs.generation == rhs.generation
            && lhs.permissionAnswer == rhs.permissionAnswer
            && lhs.threadBadges == rhs.threadBadges
            && lhs.showsJumpToFullChat == rhs.showsJumpToFullChat
            && lhs.isMessageExpanded == rhs.isMessageExpanded
        else { return false }
        if case let .item(timelineItem) = lhs.entry,
           case .permissionRequest = timelineItem.item.kind
        {
            return lhs.canAnswerPermission == rhs.canAnswerPermission
        }
        return true
    }
}

struct CoordinatorChatFailureCardState: Equatable {
    let reason: String
    let isTimelineEmpty: Bool
    let isUnauthenticated: Bool
    let isCodexTarget: Bool
    let isRecoveringDriverFailure: Bool
    let isSwitchingToTerminal: Bool
    let isConnected: Bool
}

struct CoordinatorChatLiveTailState: Equatable {
    let streamingDisplay: CoordinatorChatStreamingDisplay?
    let outgoing: [CoordinatorChatOutgoingMessage]
    let queuedMessageLabel: String
    let failureCard: CoordinatorChatFailureCardState?

    var isEmpty: Bool {
        streamingDisplay == nil && outgoing.isEmpty && failureCard == nil
    }
}

struct CoordinatorChatSegmentActions {
    var onAnswerPermission: (String, String) -> Void
    var onCancelQueuedMessage: (String) -> Void = { _ in }
    var onRetrySend: (String) -> Void
    var onEditFailedSend: (String) -> Void
    var onDismissFailedSend: (String) -> Void
    var onRetryCoordinatorStart: () -> Void
    var onReturnToClaudeCoordinator: () -> Void
    var onSwitchToTerminalCoordinator: () -> Void
    var onSelectThread: (String, String) -> Void = { _, _ in }
    var onShowInFullChat: (String) -> Void = { _ in }
    var onSetMessageExpanded: (String, Bool) -> Void = { _, _ in }
}

/// Renders one virtualized `.lazy` transcript segment.
///
/// Conforms to `Equatable` so background-agent updates, status telemetry, and
/// edits in other segments never force SwiftUI to re-evaluate an untouched
/// `LazyVStack` or re-estimate its offscreen rows.
struct CoordinatorChatLazySegmentView: View, @MainActor Equatable {
    let segmentID: String
    let anchorAtEnd: Bool
    let rowSpacing: CGFloat
    let rows: [CoordinatorChatRenderedTimelineRow]
    var liveTailBox: CoordinatorChatLiveTailBox? = nil
    var measuresTrailingRows = false
    var actions: CoordinatorChatSegmentActions

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.segmentID == rhs.segmentID
            && lhs.anchorAtEnd == rhs.anchorAtEnd
            && lhs.measuresTrailingRows == rhs.measuresTrailingRows
            && lhs.rowSpacing == rhs.rowSpacing
            && lhs.rows == rhs.rows
            && lhs.liveTailBox === rhs.liveTailBox
    }

    var body: some View {
        // Keep a bounded set at the identity anchor measured. Tiny lazy runs
        // otherwise change estimates when remounted during Jump to latest,
        // shifting even a fully mounted reply by a few pixels on each pass.
        // The anchor side never changes as a live run appends or history prepends.
        // These measured rows also stop estimated heights from stranding a
        // marker-based tail scroll beyond the realized markdown rows.
        let measuredCount = CoordinatorChatTimelineSegment.mountedRunLimit
        // Closing a live run must not rename it or move its leading measured
        // rows: doing so re-estimates history above an unpinned reader. Keep
        // that prefix stable and measure a bounded suffix beside the new reply.
        let trailingCount = measuresTrailingRows && !anchorAtEnd
            ? min(measuredCount, max(0, rows.count - measuredCount)) : 0
        let lazyRows = anchorAtEnd ? rows.dropLast(measuredCount)
            : rows.dropFirst(measuredCount).dropLast(trailingCount)
        VStack(alignment: .leading, spacing: rowSpacing) {
            if !anchorAtEnd {
                ForEach(rows.prefix(measuredCount)) { row in
                    rowView(row, isAlwaysMounted: true)
                }
            }
            if !lazyRows.isEmpty || (!anchorAtEnd && liveTailBox != nil) {
                LazyVStack(alignment: .leading, spacing: rowSpacing) {
                    ForEach(lazyRows) { row in
                        rowView(row, isAlwaysMounted: false)
                    }
                    if !anchorAtEnd, let liveTailBox {
                        CoordinatorChatLiveTailHost(box: liveTailBox, actions: actions)
                    }
                }
            }
            if trailingCount > 0 {
                ForEach(rows.suffix(trailingCount)) { row in
                    rowView(row, isAlwaysMounted: true)
                }
            }
            if anchorAtEnd {
                ForEach(rows.suffix(measuredCount)) { row in
                    rowView(row, isAlwaysMounted: true)
                }
                if let liveTailBox {
                    CoordinatorChatLiveTailHost(box: liveTailBox, actions: actions)
                }
            }
        }
        .modifier(CoordinatorChatRowFrameProbe(id: segmentID, tracksScrollAnchor: false))
    }

    private func rowView(_ row: CoordinatorChatRenderedTimelineRow, isAlwaysMounted: Bool) -> some View {
        CoordinatorChatTimelineRowView(
            row: row,
            isAlwaysMounted: isAlwaysMounted,
            onAnswerPermission: actions.onAnswerPermission,
            onSelectThread: actions.onSelectThread,
            onShowInFullChat: actions.onShowInFullChat,
            onSetMessageExpanded: actions.onSetMessageExpanded
        )
    }
}

struct CoordinatorChatTimelineRowView: View, @MainActor Equatable {
    let row: CoordinatorChatRenderedTimelineRow
    var isAlwaysMounted = true
    var allowsOffscreenFreeze = false
    var onAnswerPermission: (String, String) -> Void
    var onSelectThread: (String, String) -> Void = { _, _ in }
    var onShowInFullChat: (String) -> Void = { _ in }
    var onSetMessageExpanded: (String, Bool) -> Void = { _, _ in }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.row == rhs.row
            && lhs.isAlwaysMounted == rhs.isAlwaysMounted
            && lhs.allowsOffscreenFreeze == rhs.allowsOffscreenFreeze
    }

    var body: some View {
        switch row.entry {
        case let .sessionDivider(divider):
            CoordinatorChatSessionDividerView(divider: divider)
                .equatable()
                .modifier(CoordinatorChatRowFrameProbe(id: row.entry.id))
                .id(row.entry.id)
        case let .compactionDivider(id, _):
            CoordinatorChatCompactionDividerView(id: id)
                .equatable()
                .modifier(CoordinatorChatRowFrameProbe(id: row.entry.id))
                .id(row.entry.id)
        case let .item(timelineItem):
            if let liveAgentBox = row.liveAgentBox {
                CoordinatorChatLiveAgentItemRow(
                    box: liveAgentBox,
                    coordinatorIsWaiting: row.coordinatorIsWaiting
                )
                .modifier(CoordinatorChatThreadJumpStrip(
                    badges: row.threadBadges,
                    showsJumpToFullChat: row.showsJumpToFullChat,
                    onSelectThread: { threadId in onSelectThread(threadId, timelineItem.id) },
                    onShowInFullChat: { onShowInFullChat(timelineItem.id) }
                ))
                .modifier(CoordinatorChatRowFrameProbe(id: row.entry.id))
                .modifier(CoordinatorChatRowTextTracking(
                    entryID: row.entry.id,
                    allowsOffscreenFreeze: allowsOffscreenFreeze
                ))
                .id(row.entry.id)
            } else {
                CoordinatorChatItemRow(
                    item: timelineItem.item,
                    entryID: timelineItem.id,
                    agentItems: row.agentItems,
                    toolRun: timelineItem.toolRun,
                    peerAgent: row.peerAgent,
                    coordinatorIsWaiting: row.coordinatorIsWaiting,
                    generation: row.generation,
                    permissionAnswer: row.permissionAnswer,
                    canAnswerPermission: row.canAnswerPermission,
                    onAnswerPermission: onAnswerPermission,
                    threadBadges: row.threadBadges,
                    showsJumpToFullChat: row.showsJumpToFullChat,
                    isExpanded: row.isMessageExpanded,
                    onSetExpanded: { onSetMessageExpanded(timelineItem.id, $0) },
                    onSelectThread: { threadId in onSelectThread(threadId, timelineItem.id) },
                    onShowInFullChat: { onShowInFullChat(timelineItem.id) }
                )
                .equatable()
                .modifier(CoordinatorChatRowFrameProbe(id: row.entry.id))
                .modifier(CoordinatorChatRowTextTracking(
                    entryID: row.entry.id,
                    allowsOffscreenFreeze: allowsOffscreenFreeze
                ))
                .id(row.entry.id)
            }
        }
    }
}

private struct CoordinatorChatLiveAgentItemRow: View {
    let box: CoordinatorChatLiveAgentBox
    let coordinatorIsWaiting: Bool

    var body: some View {
        CoordinatorChatAgentRow(
            item: box.item,
            agent: box.agent,
            items: box.descendants,
            coordinatorIsWaiting: coordinatorIsWaiting
        )
    }
}

/// Narrow `@Observable` observer so streaming deltas only re-evaluate the live
/// tail rather than the enclosing `LazyVStack` or `ScrollView`.
struct CoordinatorChatLiveTailHost: View {
    let box: CoordinatorChatLiveTailBox
    var actions: CoordinatorChatSegmentActions

    var body: some View {
        if let state = box.state {
            CoordinatorChatLiveTailView(state: state, actions: actions)
        }
    }
}

/// Renders streaming replies, pending/failed outgoing sends, and inline failure
/// state at the end of the transcript.
struct CoordinatorChatLiveTailView: View {
    let state: CoordinatorChatLiveTailState
    var actions: CoordinatorChatSegmentActions

    var body: some View {
        if let streaming = state.streamingDisplay {
            CoordinatorChatStreamingRow(display: streaming)
                .equatable()
                .modifier(CoordinatorChatRowFrameProbe(id: "streaming-\(streaming.itemId)"))
                .id("streaming-\(streaming.itemId)")
        }

        ForEach(state.outgoing) { message in
            CoordinatorChatOutgoingRow(
                message: message,
                queuedLabel: state.queuedMessageLabel,
                onRetry: { actions.onRetrySend(message.clientMessageId) },
                onEdit: { actions.onEditFailedSend(message.clientMessageId) },
                onDismiss: { actions.onDismissFailedSend(message.clientMessageId) },
                onCancel: { actions.onCancelQueuedMessage(message.clientMessageId) }
            )
            .modifier(CoordinatorChatRowFrameProbe(id: "outgoing-\(message.clientMessageId)"))
            .id("outgoing-\(message.clientMessageId)")
        }

        if let failureCard = state.failureCard {
            CoordinatorChatFailureCardView(state: failureCard, actions: actions)
                .modifier(CoordinatorChatRowFrameProbe(id: "coordinator-chat-failure"))
                .id("coordinator-chat-failure")
        }
    }
}

struct CoordinatorChatFailureCardView: View {
    let state: CoordinatorChatFailureCardState
    var actions: CoordinatorChatSegmentActions

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .font(.callout)
                Text(state.isTimelineEmpty ? "Coordinator chat could not start" : "Coordinator chat stopped")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.primary)
            }

            Text(state.reason)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)

            if state.isUnauthenticated {
                Group {
                    if state.isCodexTarget {
                        Text("Run `codex login` in a terminal to sign in, then retry or return to Claude.")
                    } else {
                        Text("Run `claude login` in a terminal to sign in, or switch back to the terminal coordinator.")
                    }
                }
                .font(.caption2)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }

            if state.isCodexTarget {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Button {
                            actions.onRetryCoordinatorStart()
                        } label: {
                            if state.isRecoveringDriverFailure {
                                HStack(spacing: 6) {
                                    ProgressView().controlSize(.small)
                                    Text("Retrying…")
                                }
                            } else {
                                Label("Retry", systemImage: "arrow.clockwise")
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .disabled(state.isRecoveringDriverFailure || state.isSwitchingToTerminal || !state.isConnected)
                        .accessibilityIdentifier("coordinator-chat-retry-start")

                        Button {
                            actions.onReturnToClaudeCoordinator()
                        } label: {
                            Label("Return to Claude", systemImage: "arrow.uturn.backward")
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(state.isRecoveringDriverFailure || state.isSwitchingToTerminal || !state.isConnected)
                        .accessibilityIdentifier("coordinator-chat-return-to-claude")
                    }

                    Button {
                        actions.onSwitchToTerminalCoordinator()
                    } label: {
                        if state.isSwitchingToTerminal {
                            HStack(spacing: 6) {
                                ProgressView().controlSize(.small)
                                Text("Switching to terminal coordinator…")
                            }
                        } else {
                            Label("Switch to terminal coordinator", systemImage: "terminal")
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(state.isSwitchingToTerminal || state.isRecoveringDriverFailure || !state.isConnected)
                    .accessibilityIdentifier("coordinator-chat-switch-to-terminal")
                }
            } else {
                Button {
                    actions.onSwitchToTerminalCoordinator()
                } label: {
                    if state.isSwitchingToTerminal {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.small)
                            Text("Switching to terminal coordinator…")
                        }
                    } else {
                        Label("Switch to terminal coordinator", systemImage: "terminal")
                    }
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .disabled(state.isSwitchingToTerminal || state.isRecoveringDriverFailure || !state.isConnected)
                .accessibilityIdentifier("coordinator-chat-switch-to-terminal")
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.orange.opacity(0.10))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Color.orange.opacity(0.35), lineWidth: 1)
        )
        .accessibilityIdentifier("coordinator-chat-failure-card")
        .textSelection(.enabled)
    }
}
