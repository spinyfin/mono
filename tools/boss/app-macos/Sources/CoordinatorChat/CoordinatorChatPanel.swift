import SwiftUI

/// Native SwiftUI coordinator chat panel mounted inside
/// `ContentView.workBossPanel` when the chat backend is live or has failed to
/// start.
///
/// Renders completed conversation items with tail-follow and "Jump to
/// latest", keeps the streaming tail split from already-settled blocks, routes
/// work-item links (`T<n>` / `P<n>`) through `RevealWorkItem`, and shows an
/// inline failure card with "Switch to terminal coordinator" whenever the chat
/// backend cannot start or stops.
///
/// The input side sits under the conversation: sent messages not yet echoed
/// by the conversation (pending, queued, failed), a status row with context
/// usage and Stop, and the composer. Typing with transcript text selected
/// quotes it into the composer.
struct CoordinatorChatPanel: View {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @ObservedObject var model: CoordinatorChatModel

    @State private var follow = CoordinatorChatFollowState()

    private static let bottomAnchorID = "coordinator-chat-bottom"
    private static let bottomPadding: CGFloat = 12
    private static let rowSpacing: CGFloat = 10

    var body: some View {
        let _ = AppIdleMeasurement.active?.work["chat_body", default: 0] += 1
        let _ = renderProbe.map { $0.panelEvaluations += 1 }
        VStack(spacing: 0) {
            CoordinatorThreadsPane(
                threads: model.threads,
                onReveal: { model.requestRevealWorkItem($0) }
            )

            if model.revealErrorMessage != nil || !model.revealChoices.isEmpty {
                revealErrorBanner
                Divider()
            }

            if model.timelineEntries.isEmpty && model.streamingDisplay == nil && model.outgoing.isEmpty {
                if let failureReason = model.failureReason {
                    ScrollView {
                        failureStateCard(reason: failureReason)
                            .padding(14)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    VStack(spacing: 0) {
                        // A failed initial history fetch leaves the transcript
                        // empty; keep its Retry control reachable.
                        if model.historyLoadError != nil {
                            historyPaginationHeader
                                .padding(.horizontal, 12)
                        }
                        emptyOrStartingState
                    }
                }
            } else {
                conversationList
            }

            Divider()
            CoordinatorChatStatusRow(model: model)
            CoordinatorChatComposer(model: model)
        }
        // Escape stops the turn from anywhere inside the panel; the composer
        // handles it itself while it has focus.
        .onKeyPress(.escape) {
            model.requestStop() ? .handled : .ignored
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(nsColor: .textBackgroundColor))
        .environment(\.coordinatorChatTailFollowControl, CoordinatorChatTailFollowControl(state: follow))
        .environment(\.openURL, OpenURLAction { url in
            if let workItemID = CoordinatorChatLinks.workItemID(from: url) {
                model.requestRevealWorkItem(workItemID)
                return .handled
            }
            return .systemAction
        })
    }

    // MARK: - Conversation List

    private var conversationList: some View {
        let waitingAgentIds = Set(model.waitingAgents.map(\.sessionId))
        let isFollowing = follow.isFollowing
        let segments = CoordinatorChatTimelineSegment.segments(of: model.timelineEntries)
        let lazyTailID: String? = if case .lazy? = segments.last {
            segments.last?.id
        } else {
            nil
        }
        return ZStack(alignment: .bottomTrailing) {
            ScrollView {
                // Oversized messages must keep their measured height; the
                // rows between them are virtualized. See the segment type.
                VStack(alignment: .leading, spacing: 0) {
                    VStack(alignment: .leading, spacing: Self.rowSpacing) {
                        historyPaginationHeader

                        ForEach(segments) { segment in
                            switch segment {
                            case let .mounted(entry):
                                timelineRow(entry, waitingAgentIds: waitingAgentIds)
                            case let .lazy(entries, _):
                                LazyVStack(alignment: .leading, spacing: Self.rowSpacing) {
                                    ForEach(entries) { entry in
                                        timelineRow(entry, waitingAgentIds: waitingAgentIds)
                                    }
                                    if segment.id == lazyTailID {
                                        liveTail
                                    }
                                }
                                .scrollTargetLayout()
                                .modifier(CoordinatorChatRowFrameProbe(id: segment.id))
                            }
                        }

                        if lazyTailID == nil {
                            liveTail
                        }
                    }
                    .scrollTargetLayout()
                    .padding([.top, .horizontal], 12)
                    .padding(.bottom, Self.bottomPadding)
                    .frame(maxWidth: .infinity, alignment: .leading)

                    // Place the bottom marker after the transcript padding so
                    // marker-based and edge-based bottom scrolls land on the
                    // same offset instead of jumping by 12 points.
                    bottomAnchor(height: 1)
                }
                .scrollTargetLayout()
                .coordinateSpace(.named(CoordinatorChatRowFrameProbe.coordinateSpace))
                .background(CoordinatorChatScrollLayoutCapture(
                    follow: follow,
                    historyPrependVersion: model.historyPrependVersion,
                    contentVersion: model.scrollVersion
                ))
                .background(CoordinatorChatSelectionQuoteCapture())
            }
            // Markdown blocks own rich selection via `.textual.textSelection(.enabled)`
            // and plain-text rows opt in on their leaf `Text` views; applying a second
            // SwiftUI `.textSelection(.enabled)` on the outer ScrollView nests two
            // selection containers over every markdown block.
            .modifier(CoordinatorChatScrollFollowing(
                follow: follow,
                bottomTarget: Self.bottomAnchorID,
                appendedMessageTarget: appendedMessageTarget,
                contentVersion: model.scrollVersion,
                sendVersion: model.sendScrollVersion,
                onNearTop: { model.loadOlderHistoryIfNeeded() }
            ))

            if !isFollowing {
                Button {
                    follow.pinToBottom()
                } label: {
                    Label("Jump to latest", systemImage: "arrow.down.to.line")
                        .font(.caption.weight(.medium))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .shadow(color: .black.opacity(0.18), radius: 4, y: 2)
                .padding(12)
                .help("Scroll to the latest coordinator activity and resume tail-follow")
                .accessibilityIdentifier("coordinator-chat-jump-to-latest")
            }
        }
    }

    private var appendedMessageTarget: String? {
        guard model.streamingDisplay == nil, model.outgoing.isEmpty, model.failureReason == nil,
              case let .item(entry)? = model.timelineEntries.last,
              entry.isLive, case .message = entry.item.kind else { return nil }
        return entry.id
    }

    /// Keep streaming replies and pending sends in the final lazy run so
    /// SwiftUI places them after its realized rows. As siblings of the run,
    /// they were positioned using its estimated height and could overlap a
    /// completed markdown reply that grew after its initial layout.
    @ViewBuilder
    private var liveTail: some View {
        if let streaming = model.streamingDisplay {
            CoordinatorChatStreamingRow(display: streaming)
                .equatable()
                .modifier(CoordinatorChatRowFrameProbe(id: "streaming-\(streaming.itemId)"))
                .id("streaming-\(streaming.itemId)")
        }

        ForEach(model.outgoing) { message in
            CoordinatorChatOutgoingRow(
                message: message,
                queuedLabel: model.queuedMessageLabel,
                onRetry: { model.retrySend(clientMessageId: message.clientMessageId) },
                onEdit: { model.editFailedSend(clientMessageId: message.clientMessageId) },
                onDismiss: { model.dismissFailedSend(clientMessageId: message.clientMessageId) }
            )
            .modifier(CoordinatorChatRowFrameProbe(id: "outgoing-\(message.clientMessageId)"))
            .id("outgoing-\(message.clientMessageId)")
        }

        if let failureReason = model.failureReason {
            failureStateCard(reason: failureReason)
                .id("coordinator-chat-failure")
        }
    }

    /// Keep the scroll target outside the lazy run so its bottom edge tracks
    /// the document edge, including the transcript padding.
    private func bottomAnchor(height: CGFloat) -> some View {
        Color.clear
            .frame(height: height)
            .modifier(CoordinatorChatRowFrameProbe(id: Self.bottomAnchorID))
            .id(Self.bottomAnchorID)
    }

    @ViewBuilder
    private var historyPaginationHeader: some View {
        if model.isLoadingOlderHistory {
            HStack(spacing: 6) {
                ProgressView()
                    .controlSize(.mini)
                Text("Loading earlier messages…")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 4)
            .accessibilityIdentifier("coordinator-chat-history-loading")
        } else if let error = model.historyLoadError {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle")
                    .font(.caption2)
                    .foregroundStyle(.orange)
                Text(error)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                Button("Retry") {
                    follow.pauseFollowing()
                    _ = model.retryOlderHistoryLoad()
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 4)
            .accessibilityIdentifier("coordinator-chat-history-error")
        } else if model.hasMoreHistory {
            HStack {
                Spacer()
                Button {
                    follow.pauseFollowing()
                    _ = model.loadOlderHistoryIfNeeded()
                } label: {
                    Label("Load earlier messages", systemImage: "clock.arrow.circlepath")
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 4)
                        .background(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(Color.secondary.opacity(0.08))
                        )
                }
                .buttonStyle(.plain)
                .disabled(!model.isConnected)
                .accessibilityIdentifier("coordinator-chat-load-earlier")
                Spacer()
            }
            .padding(.vertical, 2)
        }
    }

    @ViewBuilder
    private func timelineRow(_ entry: CoordinatorChatTimelineEntry, waitingAgentIds: Set<String>) -> some View {
        switch entry {
        case let .sessionDivider(divider):
            CoordinatorChatSessionDividerView(divider: divider)
                .equatable()
                .modifier(CoordinatorChatRowFrameProbe(id: entry.id))
                .id(entry.id)
        case let .compactionDivider(id, _):
            CoordinatorChatCompactionDividerView(id: id)
                .equatable()
                .id(entry.id)
        case let .item(timelineItem):
            CoordinatorChatItemRow(
                item: timelineItem.item,
                agentItems: model.agentDescendants(of: timelineItem),
                peerAgent: model.peerAgent(for: timelineItem),
                coordinatorIsWaiting: timelineItem.isLive
                    && (timelineItem.item.agent.map { waitingAgentIds.contains($0.sessionId) } ?? false),
                generation: timelineItem.generationId ?? (timelineItem.isLive ? model.generation : nil),
                permissionAnswer: timelineItem.isLive ? permissionAnswer(for: timelineItem.item) : nil,
                canAnswerPermission: timelineItem.isLive && canAnswerPermission(for: timelineItem.item),
                onAnswerPermission: { requestId, optionId in
                    model.answerPermission(requestId: requestId, optionId: optionId)
                }
            )
            .equatable()
            .modifier(CoordinatorChatRowFrameProbe(id: entry.id))
            .id(entry.id)
        }
    }

    private func permissionAnswer(for item: CoordinatorChatItem) -> CoordinatorChatPermissionAnswerState? {
        guard case let .permissionRequest(request) = item.kind else { return nil }
        return model.permissionAnswers[request.requestId]
    }

    /// Connectivity is only meaningful for permission cards. Passing the live
    /// flag to every row would make `.equatable()` miss for the whole transcript
    /// whenever the connection flips.
    private func canAnswerPermission(for item: CoordinatorChatItem) -> Bool {
        guard case .permissionRequest = item.kind else { return false }
        return model.canAnswerPermission
    }

    // MARK: - Failure State

    private func failureStateCard(reason: String) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .font(.callout)
                Text(model.timelineEntries.isEmpty ? "Coordinator chat could not start" : "Coordinator chat stopped")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.primary)
            }

            Text(reason)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)

            if model.connectionState.authState == .unauthenticated {
                Group {
                    if model.isCodexTarget {
                        Text("Run `codex login` in a terminal to sign in, then retry or return to Claude.")
                    } else {
                        Text("Run `claude login` in a terminal to sign in, or switch back to the terminal coordinator.")
                    }
                }
                .font(.caption2)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }

            if model.isCodexTarget {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Button {
                            model.requestRetryCoordinatorStart()
                        } label: {
                            if model.isRecoveringDriverFailure {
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
                        .disabled(model.isRecoveringDriverFailure || model.isSwitchingToTerminal || !model.isConnected)
                        .accessibilityIdentifier("coordinator-chat-retry-start")

                        Button {
                            model.requestReturnToClaudeCoordinator()
                        } label: {
                            Label("Return to Claude", systemImage: "arrow.uturn.backward")
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(model.isRecoveringDriverFailure || model.isSwitchingToTerminal || !model.isConnected)
                        .accessibilityIdentifier("coordinator-chat-return-to-claude")
                    }

                    Button {
                        model.requestSwitchToTerminalCoordinator()
                    } label: {
                        if model.isSwitchingToTerminal {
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
                    .disabled(model.isSwitchingToTerminal || model.isRecoveringDriverFailure || !model.isConnected)
                    .accessibilityIdentifier("coordinator-chat-switch-to-terminal")
                }
            } else {
                Button {
                    model.requestSwitchToTerminalCoordinator()
                } label: {
                    if model.isSwitchingToTerminal {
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
                .disabled(model.isSwitchingToTerminal || model.isRecoveringDriverFailure || !model.isConnected)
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

    // MARK: - Empty / Starting State

    private var emptyOrStartingState: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if model.isConnected {
                    ProgressView().controlSize(.small)
                } else {
                    Image(systemName: "bolt.slash")
                        .foregroundStyle(.secondary)
                }
                Text(emptyHeadline)
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.primary)
            }
            Text(emptySubtitle)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var emptyHeadline: String {
        if !model.isConnected {
            return "Disconnected from engine"
        }
        if model.isLoadingBacklog {
            return "Loading coordinator conversation…"
        }
        switch model.connectionState.phase {
        case .starting, .initializing:
            return "Starting coordinator…"
        case .working:
            return "Coordinator is working…"
        case .waitingForPermission:
            return "Waiting for permission"
        case .idle, .failed, .unknown:
            return "Waiting for coordinator brief…"
        }
    }

    private var emptySubtitle: String {
        if !model.isConnected {
            return "Conversation updates will resume automatically when the engine reconnects."
        }
        return "The session-start brief and the coordinator's reply will appear here."
    }

    // MARK: - Inline Reveal Error Banner

    private var revealErrorBanner: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 6) {
                Image(systemName: "exclamationmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .padding(.top, 1)
                Text(model.revealErrorMessage ?? "This id exists in more than one product — which one?")
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("coordinator-chat-reveal-error")
                Spacer(minLength: 4)
                Button {
                    model.dismissRevealError()
                } label: {
                    Image(systemName: "xmark")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .help("Dismiss")
            }
            if !model.revealChoices.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(model.revealChoices) { choice in
                        Button {
                            model.requestRevealWorkItem(choice.id)
                        } label: {
                            VStack(alignment: .leading, spacing: 1) {
                                Text(choice.productName)
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.primary)
                                Text(choice.name)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(2)
                                    .multilineTextAlignment(.leading)
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        .buttonStyle(.plain)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(Color.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 6))
                        .accessibilityIdentifier("coordinator-chat-reveal-choice-\(choice.id)")
                    }
                }
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(Color.orange.opacity(0.10))
        .accessibilityIdentifier("coordinator-chat-reveal-banner")
    }
}
