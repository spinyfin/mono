import SwiftUI

/// A worker pane's body for a run whose conversation the engine serves: its
/// conversation and a box to message or interrupt it, under a banner when the
/// run needs telling about. Draws with the coordinator chat's row views, and
/// is never blank.
struct WorkerConversationPane: View {
    let store: WorkerConversationStore
    let runId: String
    /// Nil once the engine has released the run.
    let live: WorkerSlotLiveSlice?
    var isVisible = true

    @State private var owner = UUID()

    private var watchTarget: String? { isVisible ? runId : nil }

    var body: some View {
        let model = store.model(runId: runId)
        VStack(spacing: 0) {
            WorkerConversationStatusBar(model: model, live: live) { store.reload(runId: runId) }
            WorkerConversationTimeline(model: model) { store.reload(runId: runId) }
                .id(runId)
            Divider()
            WorkerConversationComposer(model: model, live: live)
                .id(runId)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Color(nsColor: .textBackgroundColor))
        .environment(\.coordinatorChatSpeakers, .worker)
        .environment(\.coordinatorChatAgentStatusClock, store.usesAgentStatusClock)
        .compositorSurface(visible: isVisible)
        .onAppear { store.watch(watchTarget, owner: owner) }
        .onChange(of: watchTarget) { _, target in store.watch(target, owner: owner) }
        .onDisappear { store.watch(nil, owner: owner) }
        // Releasing the run ends the live state; read the final conversation.
        .onChange(of: live == nil) { _, released in
            if released, isVisible { store.reload(runId: runId) }
        }
        .accessibilityIdentifier("worker-conversation-pane")
    }
}

/// The conversation pane for a host that does not already pass live state in:
/// follows the one run's live value itself.
struct WorkerConversationLivePane: View {
    let store: WorkerConversationStore
    let liveStates: LiveWorkerStateStore
    let runId: String
    let isVisible: Bool
    @State private var live: WorkerLiveState?

    init(store: WorkerConversationStore, liveStates: LiveWorkerStateStore, runId: String, isVisible: Bool) {
        self.store = store
        self.liveStates = liveStates
        self.runId = runId
        self.isVisible = isVisible
        _live = State(initialValue: liveStates.byRunID[runId])
    }

    var body: some View {
        WorkerConversationPane(
            store: store, runId: runId, live: live.map(WorkerSlotLiveSlice.init), isVisible: isVisible
        )
        .onReceive(liveStates.$byRunID.map { $0[runId] }.removeDuplicates()) { live = $0 }
    }
}

extension CoordinatorChatSpeakers {
    /// The same transcript, seen from a worker's pane.
    static let worker = CoordinatorChatSpeakers(
        agentName: "Worker",
        engineName: "Message to worker",
        engineTurnLabel: "Turn ended",
        sessionStartedLabel: "Worker session started",
        loginRequiredHint: nil
    )
}

extension WorkerConversationModel {
    func statusInput(live: WorkerSlotLiveSlice?) -> WorkerConversationStatus.Input {
        WorkerConversationStatus.Input(
            loadPhase: loadPhase,
            runStatus: runStatus,
            phase: state.phase,
            apiRetry: state.apiRetry,
            live: live,
            hasContent: hasContent
        )
    }
}

// MARK: - Status

private struct WorkerConversationStatusBar: View {
    let model: WorkerConversationModel
    let live: WorkerSlotLiveSlice?
    let onRetry: () -> Void

    /// Draws nothing, divider included, when there is no status.
    var body: some View {
        if let status = WorkerConversationStatus.resolve(model.statusInput(live: live)) {
            banner(status)
            Divider()
        }
    }

    private func banner(_ status: WorkerConversationStatus) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            icon(status.kind)
                .frame(width: 14)
            VStack(alignment: .leading, spacing: 1) {
                Text(status.title)
                    .font(.caption.weight(.semibold))
                    .lineLimit(2)
                if let detail = status.detail, !detail.isEmpty {
                    EngineText(detail)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }
            Spacer(minLength: 0)
            if status.kind == .unavailable {
                Button("Retry", action: onRetry)
                    .controlSize(.small)
                    .accessibilityIdentifier("worker-conversation-retry")
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(tint(status.kind))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("worker-conversation-status")
    }

    @ViewBuilder
    private func icon(_ kind: WorkerConversationStatus.Kind) -> some View {
        switch kind {
        case .retrying:
            Image(systemName: "clock.arrow.circlepath").foregroundStyle(.orange)
        case .waiting:
            Image(systemName: "hourglass").foregroundStyle(.blue)
        case .stuck:
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.red)
        case .unavailable, .failed:
            Image(systemName: "xmark.octagon.fill").foregroundStyle(.red)
        case .finished:
            Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
        }
    }

    private func tint(_ kind: WorkerConversationStatus.Kind) -> Color {
        switch kind {
        case .retrying: Color.orange.opacity(0.12)
        case .waiting: Color.blue.opacity(0.08)
        case .stuck, .failed, .unavailable: Color.red.opacity(0.10)
        case .finished: Color.clear
        }
    }
}

// MARK: - Timeline

private struct WorkerConversationTimeline: View {
    let model: WorkerConversationModel
    let onRetry: () -> Void

    @State private var follow = CoordinatorChatFollowState()

    private static let bottomID = "worker-conversation-bottom"

    var body: some View {
        if model.hasContent {
            transcript
        } else {
            placeholder
        }
    }

    @ViewBuilder
    private var placeholder: some View {
        VStack(spacing: 8) {
            switch model.loadPhase {
            case .loading:
                ProgressView()
                    .controlSize(.small)
                Text("Loading the conversation…")
            case let .failed(reason):
                Text("Conversation could not be loaded")
                    .fontWeight(.semibold)
                EngineText(reason)
                    .multilineTextAlignment(.center)
                    .textSelection(.enabled)
                Button("Retry", action: onRetry)
                    .controlSize(.small)
            case .loaded:
                Text("No messages yet")
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .padding(12)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var transcript: some View {
        ZStack(alignment: .bottomTrailing) {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    LazyVStack(alignment: .leading, spacing: 8) {
                        if model.isLoadingOlder {
                            ProgressView()
                                .controlSize(.small)
                                .frame(maxWidth: .infinity)
                        }
                        if model.hasOlder, !model.isLoadingOlder {
                            Button("Load earlier messages") {
                                follow.pauseFollowing()
                                model.loadOlderIfNeeded()
                            }
                            .buttonStyle(.plain)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .frame(maxWidth: .infinity)
                            .accessibilityIdentifier("worker-conversation-load-earlier")
                        }
                        ForEach(model.visibleRows) { row in
                            WorkerConversationRowView(row: row)
                                .equatable()
                                .modifier(CoordinatorChatRowFrameProbe(id: row.id))
                                .modifier(CoordinatorChatRowTextTracking(entryID: row.id))
                                .id(row.id)
                        }
                        if let streaming = model.streaming {
                            CoordinatorChatStreamingRow(display: streaming)
                                .equatable()
                        }
                    }
                    .scrollTargetLayout()
                    .padding([.top, .horizontal], 10)
                    .padding(.bottom, 10)
                    .frame(maxWidth: .infinity, alignment: .leading)

                    Color.clear
                        .frame(height: 1)
                        .modifier(CoordinatorChatRowFrameProbe(id: Self.bottomID, tracksScrollAnchor: false))
                        .id(Self.bottomID)
                }
                .scrollTargetLayout()
                .coordinateSpace(.named(CoordinatorChatRowFrameProbe.coordinateSpace))
                .background(CoordinatorChatScrollLayoutCapture(
                    follow: follow,
                    historyPrependVersion: model.historyPrependVersion,
                    contentVersion: model.contentVersion
                ))
            }
            .modifier(CoordinatorChatScrollFollowing(
                follow: follow,
                bottomTarget: Self.bottomID,
                appendedMessageTarget: nil,
                contentVersion: model.contentVersion,
                sendVersion: model.sendVersion,
                onNearTop: { model.loadOlderIfNeeded() },
                onFollowStateChanged: { model.noteViewportFollowing($0) }
            ))
            .onAppear {
                follow.visibleAnchorResolver = { ids in
                    model.visibleRows.first { ids.contains($0.id) }?.id
                }
            }

            if !follow.isBottomVisible {
                CoordinatorChatJumpToLatestButton(labelPadding: CGSize(width: 8, height: 4)) {
                    follow.pinToBottom()
                }
                .padding(8)
                .accessibilityIdentifier("worker-conversation-jump-to-latest")
            }
        }
        .environment(\.coordinatorChatTailFollowControl, CoordinatorChatTailFollowControl(state: follow))
        .environment(\.coordinatorChatToolRunExpansion, model.toolRunExpansion)
    }
}

/// `Equatable` so a push that changes one row does not re-render the rest.
private struct WorkerConversationRowView: View, @MainActor Equatable {
    let row: WorkerConversationRow

    var body: some View {
        if row.isBrief, case let .message(message) = row.item.kind {
            WorkerConversationBrief(text: message.text)
        } else {
            CoordinatorChatItemRow(item: row.item, agentItems: row.agentItems, toolRun: row.toolRun)
        }
    }
}

/// The worker's opening instructions: long, and read only when wanted.
private struct WorkerConversationBrief: View {
    let text: String
    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            FullRowDisclosureHeader(isExpanded: $expanded) {
                HStack(spacing: 6) {
                    Image(systemName: "doc.text")
                    Text("Brief")
                        .fontWeight(.semibold)
                    Text(text.split(whereSeparator: \.isNewline).first.map(String.init) ?? "")
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    Spacer(minLength: 0)
                }
                .font(.caption)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("worker-conversation-brief")
            if expanded {
                CoordinatorChatMarkdownBlockView(markdown: text)
                    .equatable()
            }
        }
        .padding(8)
        .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(Color.secondary.opacity(0.08)))
        .onAppear { if startsExpanded { expanded = true } }
    }
}

// MARK: - Composer

/// Separate from the pane so typing re-evaluates only this view.
private struct WorkerConversationComposer: View {
    @Bindable var model: WorkerConversationModel
    let live: WorkerSlotLiveSlice?

    private var runIsOver: Bool {
        WorkerConversationStatus.runIsOver(model.statusInput(live: live))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            caption
            if runIsOver {
                Text("This run is over; it takes no more messages.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                // There is no composer to hold an unsent message any more.
                if !model.draft.isEmpty {
                    Text(model.draft)
                        .font(.system(size: 13))
                        .textSelection(.enabled)
                        .lineLimit(6)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityIdentifier("worker-conversation-unsent-message")
                }
            } else {
                entry
            }
        }
        .padding(8)
        // Also catches a "queued" reply that arrives after the run has ended.
        .onChange(of: runIsOver && model.sendStatus == .queued, initial: true) { _, stranded in
            if stranded { model.queuedMessageStranded() }
        }
    }

    @ViewBuilder
    private var caption: some View {
        switch model.sendStatus {
        case .idle:
            EmptyView()
        case .sending:
            note("Sending…", isError: false)
        case .queued:
            note("Queued: the worker will get the message when it can take it.", isError: false)
        case let .failed(reason):
            note("Not sent: \(reason)", isError: true)
        }
        switch model.interruptStatus {
        case .idle:
            EmptyView()
        case .requested:
            note("Interrupting…", isError: false)
        case .sent:
            note("Interrupt sent.", isError: false)
        case let .failed(reason):
            note("Not interrupted: \(reason)", isError: true)
        }
    }

    private func note(_ text: String, isError: Bool) -> some View {
        EngineText(text)
            .font(.caption)
            .foregroundStyle(isError ? Color.red : Color.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }

    private var entry: some View {
        HStack(alignment: .bottom, spacing: 8) {
            CoordinatorChatComposerField(
                text: $model.draft,
                showsPlaceholder: model.draft.isEmpty,
                placeholder: "Message the worker…",
                placeholderLineLimit: 1,
                onSend: { model.sendDraft() },
                onStop: {
                    guard live?.activity == .working else { return false }
                    model.interrupt()
                    return true
                },
                accessibilityIdentifier: "worker-conversation-composer",
                accessibilityLabel: "Message the worker"
            )

            CoordinatorChatSendButton(iconSize: 22, isEnabled: model.canSend) {
                model.sendDraft()
            }
            .help("Send (Return). Shift-Return inserts a newline.")
            .accessibilityIdentifier("worker-conversation-send")
            .padding(.bottom, 6)

            Button {
                model.interrupt()
            } label: {
                Image(systemName: "stop.circle")
                    .font(.system(size: 22))
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .help("Interrupt the worker's current turn")
            .accessibilityLabel("Interrupt")
            .accessibilityIdentifier("worker-conversation-interrupt")
            .padding(.bottom, 6)
        }
    }
}
