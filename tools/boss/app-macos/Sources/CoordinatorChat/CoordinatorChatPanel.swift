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
struct CoordinatorChatPanel: View, @MainActor Equatable {
    let model: CoordinatorChatModel

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model
    }

    var body: some View {
        VStack(spacing: 0) {
            CoordinatorChatPanelContent(model: model)
            CoordinatorChatInputChrome(model: model)
        }
        // Escape stops the turn from anywhere inside the panel; the composer
        // handles it itself while it has focus.
        .onKeyPress(.escape) {
            model.requestStop() ? .handled : .ignored
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(nsColor: .textBackgroundColor))
        .environment(\.coordinatorChatAgentStatusClock, model.viewSlices.chrome.usesAgentStatusClock)
        .environment(\.coordinatorChatTailFollowControl, model.tailFollowControl)
        .environment(\.coordinatorChatToolRunExpansion, model.toolRunExpansion)
        .environment(\.openURL, model.openURLAction)
        .bossMarkdown()
    }
}

/// Status row and composer. Hosted in its own `NSHostingView` inside
/// `HostedCoordinatorChatPanel` so typing does not mark the conversation
/// transcript layout graph dirty.
struct CoordinatorChatInputChrome: View {
    let model: CoordinatorChatModel
    var onHeightChanged: ((CGFloat) -> Void)? = nil

    var body: some View {
        let chrome = model.viewSlices.chrome
        let stack = VStack(spacing: 0) {
            if chrome.offFilterPendingPermissionEntryID != nil {
                offFilterPermissionBanner
            }
            Divider()
            CoordinatorChatStatusRow(model: model)
            CoordinatorChatComposer(model: model)
        }
        if let onHeightChanged {
            VStack(spacing: 0) {
                stack
                    .fixedSize(horizontal: false, vertical: true)
                    .onGeometryChange(for: CGFloat.self, of: \.size.height) { height in
                        if height.isFinite, height > 1 {
                            onHeightChanged(height)
                        }
                    }
                Spacer(minLength: 0)
            }
        } else {
            stack
        }
    }

    private var offFilterPermissionBanner: some View {
        Button {
            model.showOffFilterPermission()
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                VStack(alignment: .leading, spacing: 1) {
                    Text("Waiting for permission outside this thread")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.primary)
                    Text("Show in full chat")
                        .font(.caption2)
                        .foregroundStyle(Color.accentColor)
                }
                Spacer(minLength: 4)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color.orange.opacity(0.16))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("coordinator-chat-off-filter-permission")
    }
}

struct CoordinatorChatPanelContent: View {
    let model: CoordinatorChatModel

    private var follow: CoordinatorChatFollowState { model.followState }

    var body: some View {
        let chrome = model.viewSlices.chrome
        VStack(spacing: 0) {
            CoordinatorThreadsPane(
                threads: model.threads,
                selectedThreadID: chrome.activeThreadFilter?.id ?? model.activeFilterThreadID,
                onSelectThread: { thread in
                    model.selectThreadFilter(
                        thread.id,
                        unfilteredSnapshot: follow.captureScrollSnapshot()
                    )
                },
                onReveal: { model.requestRevealWorkItem($0) }
            )

            if let filter = chrome.activeThreadFilter {
                threadFilterBanner(filter)
                Divider()
            }

            if chrome.revealErrorMessage != nil || !chrome.revealChoices.isEmpty {
                revealErrorBanner(chrome: chrome)
                Divider()
            }

            if !chrome.showsConversationList {
                if let failureCard = chrome.emptyFailureCard {
                    ScrollView {
                        CoordinatorChatFailureCardView(
                            state: failureCard,
                            actions: CoordinatorChatConversationView.makeSegmentActions(model: model)
                        )
                        .padding(14)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    VStack(spacing: 0) {
                        // A failed initial history fetch leaves the transcript
                        // empty; keep its Retry control reachable.
                        if chrome.showsEmptyPaginationHeader {
                            CoordinatorChatPaginationHeaderView(model: model)
                                .padding(.horizontal, 12)
                        }
                        emptyOrStartingState(chrome: chrome)
                    }
                }
            } else {
                CoordinatorChatConversationView(model: model)
                    .equatable()
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .environment(\.coordinatorChatAgentStatusClock, chrome.usesAgentStatusClock)
    }

    // MARK: - Empty / Starting State

    private func emptyOrStartingState(chrome: CoordinatorChatChromeSlice) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if chrome.isConnected {
                    ProgressView().controlSize(.small)
                } else {
                    Image(systemName: "bolt.slash")
                        .foregroundStyle(.secondary)
                }
                Text(chrome.emptyHeadline)
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.primary)
            }
            Text(chrome.emptySubtitle)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    // MARK: - Thread Filter Banners

    private func threadFilterBanner(_ thread: CoordinatorThreadSummary) -> some View {
        HStack(spacing: 8) {
            Image(systemName: thread.status.isArchived ? "archivebox" : "line.3.horizontal.decrease.circle.fill")
                .font(.caption)
                .foregroundStyle(Color.accentColor)
            VStack(alignment: .leading, spacing: 1) {
                Text(thread.title)
                    .font(.caption.weight(.semibold))
                    .lineLimit(1)
                Text(thread.status.isArchived ? "Closed thread · filtered view" : "Filtered to this thread")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            Button("Show all") {
                model.clearThreadFilter()
            }
            .controlSize(.mini)
            .accessibilityIdentifier("coordinator-chat-clear-thread-filter")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .background(Color.accentColor.opacity(0.08))
        .accessibilityIdentifier("coordinator-chat-thread-filter-banner")
    }

    // MARK: - Inline Reveal Error Banner

    private func revealErrorBanner(chrome: CoordinatorChatChromeSlice) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 6) {
                Image(systemName: "exclamationmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .padding(.top, 1)
                Text(chrome.revealErrorMessage ?? "This id exists in more than one product — which one?")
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
            if !chrome.revealChoices.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(chrome.revealChoices) { choice in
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

/// Owns the transcript `ScrollView` and `CoordinatorChatScrollFollowing`
/// without observing `CoordinatorChatModel`, so streaming deltas, status
/// updates, and appended rows never reconstruct `ScrollView` or dirty
/// `TransformScrollStorageEnvironment` across existing mounted messages.
private struct CoordinatorChatConversationView: View, @MainActor Equatable {
    let model: CoordinatorChatModel

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model
    }

    private static let bottomAnchorID = "coordinator-chat-bottom"
    private static let bottomPadding: CGFloat = 12
    fileprivate static let rowSpacing: CGFloat = 10

    var body: some View {
        let follow = model.followState
        let actions = Self.makeSegmentActions(model: model)
        ZStack(alignment: .bottomTrailing) {
            ScrollView {
                // Oversized messages must keep their measured height; the
                // rows between them are virtualized. See the segment type.
                VStack(alignment: .leading, spacing: 0) {
                    VStack(alignment: .leading, spacing: Self.rowSpacing) {
                        CoordinatorChatPaginationHeaderView(model: model)
                        CoordinatorChatFilteredPlaceholderView(model: model)
                        CoordinatorChatTranscriptSegmentsView(model: model, actions: actions)
                    }
                    .padding([.top, .horizontal], 12)
                    .padding(.bottom, Self.bottomPadding)
                    .frame(maxWidth: .infinity, alignment: .leading)

                    // Place the bottom marker after the transcript padding so
                    // marker-based and edge-based bottom scrolls land on the
                    // same offset instead of jumping by 12 points.
                    bottomAnchor(height: 1)
                }
                .coordinateSpace(.named(CoordinatorChatRowFrameProbe.coordinateSpace))
                .background(CoordinatorChatScrollLayoutCapture(
                    follow: follow,
                    historyPrependVersion: model.historyPrependVersion,
                    contentVersion: model.scrollVersion,
                    tailTargetID: model.currentTailRowTargetID,
                    pendingEntryJump: model.displayedScrollJump,
                    canJumpToEntry: model.canJumpToTimelineEntry,
                    isSeekingEntry: model.seekingFullChatEntryID != nil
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
                appendedMessageTarget: model.currentAppendedMessageTarget,
                contentVersion: model.scrollVersion,
                sendVersion: model.sendScrollVersion,
                pendingJump: model.displayedScrollJump,
                canJumpToEntry: { model.canJumpToTimelineEntry($0) },
                onJumpConsumed: { model.consumeScrollJump() },
                onNearTop: { model.loadOlderHistoryIfNeeded() },
                onFollowStateChanged: { model.noteViewportFollowing($0) }
            ))
            .onAppear {
                follow.visibleAnchorResolver = { ids in
                    model.firstVisibleDurableEntryID(in: ids)
                }
            }

            CoordinatorChatJumpToLatestOverlay(model: model)
        }
    }

    private func bottomAnchor(height: CGFloat) -> some View {
        Color.clear
            .frame(height: height)
            .modifier(CoordinatorChatRowFrameProbe(id: Self.bottomAnchorID, tracksScrollAnchor: false))
            .id(Self.bottomAnchorID)
    }

    static func makeSegmentActions(model: CoordinatorChatModel) -> CoordinatorChatSegmentActions {
        let follow = model.followState
        return CoordinatorChatSegmentActions(
            onAnswerPermission: { requestId, optionId in
                model.answerPermission(requestId: requestId, optionId: optionId)
            },
            onCancelQueuedMessage: { model.cancelQueuedMessage(clientMessageId: $0) },
            onRetrySend: { clientMessageId in
                model.retrySend(clientMessageId: clientMessageId)
            },
            onEditFailedSend: { clientMessageId in
                model.editFailedSend(clientMessageId: clientMessageId)
            },
            onDismissFailedSend: { clientMessageId in
                model.dismissFailedSend(clientMessageId: clientMessageId)
            },
            onRetryCoordinatorStart: {
                model.requestRetryCoordinatorStart()
            },
            onReturnToClaudeCoordinator: {
                model.requestReturnToClaudeCoordinator()
            },
            onSwitchToTerminalCoordinator: {
                model.requestSwitchToTerminalCoordinator()
            },
            onSelectThread: { threadId, entryId in
                model.selectThreadFilter(
                    threadId,
                    unfilteredSnapshot: follow.captureScrollSnapshot(fallbackEntryID: entryId)
                )
            },
            onShowInFullChat: { entryId in
                model.showInFullChat(itemUid: entryId)
            },
            onSetMessageExpanded: { entryId, expanded in
                model.setMessageExpanded(entryId, expanded)
            }
        )
    }
}

private struct CoordinatorChatJumpToLatestOverlay: View {
    let model: CoordinatorChatModel

    var body: some View {
        let follow = model.followState
        let reconcilesBottom = model.viewSlices.chrome.reconcilesBottomVisibility
        let showsJumpToLatest = reconcilesBottom ? !follow.isBottomVisible : !follow.isFollowing
        if showsJumpToLatest {
            CoordinatorChatJumpToLatestButton(labelPadding: CGSize(width: 10, height: 6)) {
                follow.pinToBottom()
            }
            .padding(12)
            .help("Scroll to the latest coordinator activity and resume tail-follow")
            .accessibilityIdentifier("coordinator-chat-jump-to-latest")
        }
    }
}

private struct CoordinatorChatFilteredPlaceholderView: View {
    let model: CoordinatorChatModel

    var body: some View {
        switch model.viewSlices.pagination.filteredHistoryPlaceholder {
        case .loading:
            HStack(spacing: 6) {
                ProgressView()
                    .controlSize(.mini)
                Text("Loading messages…")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 4)
            .accessibilityIdentifier("coordinator-chat-filter-loading")
        case .empty:
            Text("No messages in this thread")
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 12)
                .accessibilityIdentifier("coordinator-chat-filter-empty")
        case nil:
            EmptyView()
        }
    }
}

private struct CoordinatorChatPaginationHeaderView: View {
    let model: CoordinatorChatModel

    var body: some View {
        let pagination = model.viewSlices.pagination
        let follow = model.followState
        if pagination.isLoadingOlderHistory {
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
        } else if let error = pagination.historyLoadError {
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
        } else if pagination.hasMoreHistory {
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
                .disabled(!pagination.isConnected)
                .accessibilityIdentifier("coordinator-chat-load-earlier")
                Spacer()
            }
            .padding(.vertical, 2)
        } else {
            CoordinatorChatShowEarlierButton(model: model)
        }
    }
}

private struct CoordinatorChatTranscriptSegmentsView: View {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    let model: CoordinatorChatModel
    let actions: CoordinatorChatSegmentActions

    var body: some View {
        let _ = model.viewSlices.transcriptRevision
        let _ = AppIdleMeasurement.active?.work["chat_body", default: 0] += 1
        let _ = renderProbe.map { $0.panelEvaluations += 1 }
        let waitingAgentIds = Set(model.waitingAgents.map(\.sessionId))
        let segments = model.timelineSegments
        let _ = model.syncScrollCaptureState()
        let lazyTailID: String? = if case .lazy? = segments.last {
            segments.last?.id
        } else {
            nil
        }
        ForEach(segments) { segment in
            switch segment {
            case let .mounted(entry):
                CoordinatorChatTimelineRowView(
                    row: renderedRow(for: entry, waitingAgentIds: waitingAgentIds),
                    allowsOffscreenFreeze: true,
                    onAnswerPermission: actions.onAnswerPermission,
                    onSelectThread: actions.onSelectThread,
                    onShowInFullChat: actions.onShowInFullChat,
                    onSetMessageExpanded: actions.onSetMessageExpanded
                )
                .equatable()
            case let .lazy(entries, anchorAtEnd, measuresTrailingRows):
                CoordinatorChatLazySegmentView(
                    segmentID: segment.id,
                    anchorAtEnd: anchorAtEnd,
                    rowSpacing: CoordinatorChatConversationView.rowSpacing,
                    rows: entries.map { renderedRow(for: $0, waitingAgentIds: waitingAgentIds) },
                    liveTailBox: segment.id == lazyTailID ? model.liveTailBox : nil,
                    measuresTrailingRows: measuresTrailingRows,
                    actions: actions
                )
                .equatable()
            }
        }

        if lazyTailID == nil {
            CoordinatorChatLiveTailHost(box: model.liveTailBox, actions: actions)
        }
    }

    private func renderedRow(
        for entry: CoordinatorChatTimelineEntry,
        waitingAgentIds: Set<String>
    ) -> CoordinatorChatRenderedTimelineRow {
        guard case let .item(timelineItem) = entry else {
            return CoordinatorChatRenderedTimelineRow(
                entry: entry,
                liveAgentBox: nil,
                agentItems: [],
                peerAgent: nil,
                coordinatorIsWaiting: false,
                generation: nil,
                permissionAnswer: nil,
                canAnswerPermission: false
            )
        }
        let liveAgentBox = timelineItem.isLive ? model.liveAgentBox(for: timelineItem.item) : nil
        return CoordinatorChatRenderedTimelineRow(
            entry: entry,
            liveAgentBox: liveAgentBox,
            agentItems: liveAgentBox == nil ? model.agentDescendants(of: timelineItem) : [],
            peerAgent: model.peerAgent(for: timelineItem),
            coordinatorIsWaiting: timelineItem.isLive
                && (timelineItem.item.agent.map { waitingAgentIds.contains($0.sessionId) } ?? false),
            generation: timelineItem.generationId ?? (timelineItem.isLive ? model.generation : nil),
            permissionAnswer: timelineItem.isLive ? permissionAnswer(for: timelineItem.item) : nil,
            canAnswerPermission: timelineItem.isLive && canAnswerPermission(for: timelineItem.item),
            threadBadges: model.threadBadges(for: timelineItem),
            showsJumpToFullChat: model.activeFilterThreadID != nil,
            isMessageExpanded: model.messageExpansionOverride(for: timelineItem.id)
        )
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
}
