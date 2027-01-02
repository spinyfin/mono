import Foundation
import Observation

struct CoordinatorChatChromeSlice: Equatable {
    var activeThreadFilter: CoordinatorThreadSummary?
    var revealErrorMessage: String?
    var revealChoices: [WorkItemRevealChoice] = []
    var offFilterPendingPermissionEntryID: String?
    var usesAgentStatusClock = true
    var reconcilesBottomVisibility = true
    var showsConversationList = false
    var emptyFailureCard: CoordinatorChatFailureCardState?
    var showsEmptyPaginationHeader = false
    var emptyHeadline = "Waiting for coordinator brief…"
    var emptySubtitle = "The session-start brief and the coordinator's reply will appear here."
    var isConnected = true
}

struct CoordinatorChatPaginationSlice: Equatable {
    var isLoadingOlderHistory = false
    var historyLoadError: String?
    var hasMoreHistory = false
    var isConnected = true
    var canShowEarlierMessages = false
    var filteredHistoryPlaceholder: CoordinatorChatFilteredHistoryPlaceholder?
}

struct CoordinatorChatStatusSlice: Equatable {
    var summary = CoordinatorChatStatusSummary(
        connectionState: .initial,
        isConnected: true,
        queuedCount: 0,
        isStopPending: false
    )
    var apiRetry: CoordinatorChatApiRetry?
    var stopErrorMessage: String?
    var canClearChat = false
}

struct CoordinatorChatComposerSlice: Equatable {
    var sendUnavailableReason: String?
    var hasPreparingMessage = false
    var attachmentIssueMessage: String?
    var hasConversionFailedAttachment = false

    var canSend: Bool { sendUnavailableReason == nil }
}

/// Fine-grained `@Observable` slices derived from `CoordinatorChatModel` so
/// streaming deltas, scroll-version ticks, status telemetry, and in-place
/// subagent progress never invalidate the outer `ScrollView` or unrelated rows.
@MainActor
@Observable
final class CoordinatorChatViewSlices {
    var chrome = CoordinatorChatChromeSlice()
    var pagination = CoordinatorChatPaginationSlice()
    var status = CoordinatorChatStatusSlice()
    var composer = CoordinatorChatComposerSlice()
    private(set) var transcriptRevision: UInt64 = 0

    func bumpTranscript() {
        transcriptRevision &+= 1
    }
}

/// Dedicated `@Observable` container for the streaming / outgoing / failure
/// tail so 125 ms streaming flushes update only the live-tail view without
/// re-evaluating `ScrollView` or completed transcript segments.
@MainActor
@Observable
final class CoordinatorChatLiveTailBox {
    var state: CoordinatorChatLiveTailState?

    init(state: CoordinatorChatLiveTailState? = nil) {
        self.state = state
    }
}

extension CoordinatorChatModel {
    private var transcriptTailRootItem: CoordinatorChatItem? {
        let agentIds = Set(items.compactMap { $0.agent?.sessionId })
        return items.last { Self.isTranscriptRoot($0, agentIds: agentIds) }
    }

    /// Checks whether the rendered timeline has at least one row without
    /// forcing `buildTranscriptItems()` during live non-empty updates.
    var fastHasTimelineEntries: Bool {
        if let cached = cachedTimelineEntries {
            return !cached.isEmpty
        }
        if activeFilterThreadID == nil {
            if transcriptTailRootItem != nil {
                return true
            }
            if displayedHistoryItems.isEmpty {
                return false
            }
        } else if displayedHistoryItems.isEmpty && items.isEmpty {
            return false
        }
        return !timelineEntries.isEmpty
    }

    var currentAppendedMessageTarget: String? {
        guard visibleStreamingDisplay == nil, visibleOutgoing.isEmpty, failureReason == nil else {
            return nil
        }
        if let cached = cachedTimelineEntries {
            guard case let .item(entry)? = cached.last,
                  entry.isLive, case .message = entry.item.kind else { return nil }
            return entry.id
        }
        if activeFilterThreadID == nil, let lastRoot = transcriptTailRootItem {
            if case let .message(msg) = lastRoot.kind, msg.role != .peer {
                return liveItemUid(forItemId: lastRoot.id)
            }
        }
        guard case let .item(entry)? = timelineEntries.last,
              entry.isLive, case .message = entry.item.kind else { return nil }
        return entry.id
    }

    var currentTailRowTargetID: String? {
        if failureReason != nil {
            return "coordinator-chat-failure"
        }
        if let lastOutgoing = visibleOutgoing.last {
            return "outgoing-\(lastOutgoing.clientMessageId)"
        }
        if let streaming = visibleStreamingDisplay {
            return "streaming-\(streaming.itemId)"
        }
        if let cached = cachedDisplayTimeline {
            return cached.entries.last?.id
        }
        if activeFilterThreadID == nil, let lastRoot = transcriptTailRootItem {
            switch lastRoot.kind {
            case .toolCall, .turnBoundary:
                break
            case let .message(msg) where msg.role == .peer:
                break
            default:
                return liveItemUid(forItemId: lastRoot.id)
            }
        }
        return displayTimeline.entries.last?.id
    }

    func makeFailureCardState(reason: String, isTimelineEmpty: Bool) -> CoordinatorChatFailureCardState {
        CoordinatorChatFailureCardState(
            reason: reason,
            isTimelineEmpty: isTimelineEmpty,
            isUnauthenticated: connectionState.authState == .unauthenticated,
            isCodexTarget: isCodexTarget,
            isRecoveringDriverFailure: isRecoveringDriverFailure,
            isSwitchingToTerminal: isSwitchingToTerminal,
            isConnected: isConnected
        )
    }

    private var computedEmptyHeadline: String {
        if !isConnected {
            return "Disconnected from engine"
        }
        if isLoadingBacklog {
            return "Loading coordinator conversation…"
        }
        switch connectionState.phase {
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

    private var computedEmptySubtitle: String {
        if !isConnected {
            return "Conversation updates will resume automatically when the engine reconnects."
        }
        return "The session-start brief and the coordinator's reply will appear here."
    }

    func syncLiveTailSlice() {
        let hasEntries = fastHasTimelineEntries
        let state = CoordinatorChatLiveTailState(
            streamingDisplay: visibleStreamingDisplay,
            outgoing: visibleOutgoing,
            queuedMessageLabel: queuedMessageLabel,
            failureCard: failureReason.map { makeFailureCardState(reason: $0, isTimelineEmpty: !hasEntries) }
        )
        let resolved = state.isEmpty ? nil : state
        if liveTailBox.state != resolved {
            liveTailBox.state = resolved
        }
    }

    func syncChromeSlice() {
        let hasEntries = fastHasTimelineEntries
        let isEmptyUnfiltered = activeFilterThreadID == nil
            && !hasEntries
            && visibleStreamingDisplay == nil
            && visibleOutgoing.isEmpty
        let showsConversation = !isEmptyUnfiltered
        let next = CoordinatorChatChromeSlice(
            activeThreadFilter: activeThreadFilter,
            revealErrorMessage: revealErrorMessage,
            revealChoices: revealChoices,
            offFilterPendingPermissionEntryID: offFilterPendingPermissionEntryID,
            usesAgentStatusClock: usesAgentStatusClock,
            reconcilesBottomVisibility: reconcilesBottomVisibility,
            showsConversationList: showsConversation,
            emptyFailureCard: isEmptyUnfiltered ? failureReason.map { makeFailureCardState(reason: $0, isTimelineEmpty: true) } : nil,
            showsEmptyPaginationHeader: isEmptyUnfiltered && failureReason == nil && (historyLoadError != nil || canShowEarlierMessages),
            emptyHeadline: showsConversation ? "" : computedEmptyHeadline,
            emptySubtitle: showsConversation ? "" : computedEmptySubtitle,
            isConnected: isConnected
        )
        if viewSlices.chrome != next {
            viewSlices.chrome = next
        }
    }

    func syncPaginationSlice() {
        let next = CoordinatorChatPaginationSlice(
            isLoadingOlderHistory: isLoadingOlderHistory,
            historyLoadError: historyLoadError,
            hasMoreHistory: hasMoreHistory,
            isConnected: isConnected,
            canShowEarlierMessages: canShowEarlierMessages,
            filteredHistoryPlaceholder: filteredHistoryPlaceholder
        )
        if viewSlices.pagination != next {
            viewSlices.pagination = next
        }
    }

    func syncStatusSlice() {
        let next = CoordinatorChatStatusSlice(
            summary: statusSummary,
            apiRetry: apiRetryStatus,
            stopErrorMessage: stopErrorMessage,
            canClearChat: canClearChat
        )
        if viewSlices.status != next {
            viewSlices.status = next
        }
    }

    func syncComposerSlice() {
        let next = CoordinatorChatComposerSlice(
            sendUnavailableReason: sendUnavailableReason,
            hasPreparingMessage: preparingMessage != nil,
            attachmentIssueMessage: draftAttachmentLimitMessage ?? draftAttachmentOversizeMessage,
            hasConversionFailedAttachment: draftAttachments.contains { $0.rejection == .conversionFailed }
        )
        if viewSlices.composer != next {
            viewSlices.composer = next
        }
    }

    func syncScrollCaptureState() {
        followState.onScrollCaptureStateChanged?(
            scrollVersion,
            historyPrependVersion,
            currentTailRowTargetID,
            displayedScrollJump,
            seekingFullChatEntryID != nil
        )
    }

    func syncAllViewSlices(bumpTranscript: Bool) {
        if bumpTranscript {
            viewSlices.bumpTranscript()
        }
        syncLiveTailSlice()
        syncChromeSlice()
        syncPaginationSlice()
        syncStatusSlice()
        syncComposerSlice()
        syncScrollCaptureState()
    }
}
