import SwiftUI

/// Native SwiftUI coordinator chat panel mounted inside
/// `ContentView.workBossPanel` when the chat backend is live or has failed to
/// start.
///
/// Renders completed conversation items lazily with tail-follow and "Jump to
/// latest", keeps the streaming tail split from already-settled blocks, routes
/// work-item links (`T<n>` / `P<n>`) through `RevealWorkItem`, and shows an
/// inline failure card with "Switch to terminal coordinator" whenever the chat
/// backend cannot start or stops.
///
/// The input side sits under the conversation: sent messages not yet echoed
/// by the conversation (pending, queued, failed), a status row with context
/// usage and Stop, and the composer.
struct CoordinatorChatPanel: View {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @ObservedObject var model: CoordinatorChatModel

    @State private var follow = CoordinatorChatFollowState()
    @State private var scrollPosition = ScrollPosition(idType: String.self)

    private static let bottomAnchorID = "coordinator-chat-bottom"

    var body: some View {
        let _ = renderProbe.map { $0.panelEvaluations += 1 }
        VStack(spacing: 0) {
            if model.revealErrorMessage != nil || !model.revealChoices.isEmpty {
                revealErrorBanner
                Divider()
            }

            if model.transcriptItems.isEmpty && model.streamingDisplay == nil && model.outgoing.isEmpty {
                if let failureReason = model.failureReason {
                    ScrollView {
                        failureStateCard(reason: failureReason)
                            .padding(14)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    emptyOrStartingState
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
        return ZStack(alignment: .bottomTrailing) {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    ForEach(model.transcriptItems) { item in
                        CoordinatorChatItemRow(
                            item: item,
                            agentItems: model.agentDescendants(of: item),
                            peerAgent: model.peerAgent(for: item),
                            coordinatorIsWaiting: item.agent.map { waitingAgentIds.contains($0.sessionId) } ?? false,
                            generation: model.generation,
                            permissionAnswer: permissionAnswer(for: item),
                            canAnswerPermission: canAnswerPermission(for: item),
                            onAnswerPermission: { requestId, optionId in
                                model.answerPermission(requestId: requestId, optionId: optionId)
                            }
                        )
                        .equatable()
                        .id(item.id)
                    }

                    if let streaming = model.streamingDisplay {
                        CoordinatorChatStreamingRow(display: streaming)
                            .equatable()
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
                        .id("outgoing-\(message.clientMessageId)")
                    }

                    if let failureReason = model.failureReason {
                        failureStateCard(reason: failureReason)
                            .id("coordinator-chat-failure")
                    }

                    Color.clear
                        .frame(height: 1)
                        .id(Self.bottomAnchorID)
                }
                .scrollTargetLayout()
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            // Markdown blocks own rich selection via `.textual.textSelection(.enabled)`
            // and plain-text rows opt in on their leaf `Text` views; applying a second
            // SwiftUI `.textSelection(.enabled)` on the outer ScrollView nests two
            // selection containers over every markdown block.
            .scrollPosition($scrollPosition, anchor: .bottom)
            // Geometry tracks user intent only. The bound bottom target
            // stays visible through layout changes without scrolling
            // again from a geometry callback.
            .onScrollGeometryChange(for: CoordinatorChatScrollGeometry?.self) {
                follow.isUserScrolling ? CoordinatorChatScrollGeometry($0) : nil
            } action: { _, geometry in
                guard let geometry else { return }
                follow.geometryChanged(geometry)
            }
            .onScrollPhaseChange { _, phase, context in
                renderProbe?.noteScrollPhase(phase)
                let geometry = CoordinatorChatScrollGeometry(context.geometry)
                let beginsUserScroll = (phase == .interacting || phase == .decelerating)
                    && !follow.isUserScrolling
                // Release the retained target before the gesture moves it.
                if beginsUserScroll {
                    scrollPosition = ScrollPosition(idType: String.self)
                }
                let wasUserScrolling = follow.isUserScrolling
                follow.phaseChanged(phase, geometry: geometry)
                // After traversing lazy rows, their cached target positions
                // can lag the measured stack. Resume at the actual edge; new
                // content requests below register the tail target again.
                if phase == .idle, wasUserScrolling, follow.shouldFollowLayout {
                    follow.scheduleCatchUpIfNeeded(force: true) {
                        scrollPosition.scrollTo(edge: .bottom)
                    }
                }
            }
            .onChange(of: model.scrollVersion, initial: true) { _, _ in
                guard follow.shouldFollowLayout else { return }
                follow.scheduleCatchUpIfNeeded(force: true) {
                    scrollPosition.scrollTo(id: Self.bottomAnchorID, anchor: .bottom)
                }
            }
            .onChange(of: model.sendScrollVersion) { _, _ in
                follow.pinToBottom()
                follow.scheduleCatchUpIfNeeded(force: true) {
                    scrollPosition.scrollTo(id: Self.bottomAnchorID, anchor: .bottom)
                }
            }

            if !isFollowing {
                Button {
                    follow.pinToBottom()
                    follow.scheduleCatchUpIfNeeded(force: true) {
                        scrollPosition.scrollTo(id: Self.bottomAnchorID, anchor: .bottom)
                    }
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
                Text(model.items.isEmpty ? "Coordinator chat could not start" : "Coordinator chat stopped")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.primary)
            }

            Text(reason)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)

            if model.connectionState.authState == .unauthenticated {
                Text("Run `claude login` in a terminal to sign in, or switch back to the terminal coordinator.")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack(spacing: 8) {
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
                .disabled(model.isSwitchingToTerminal || !model.isConnected)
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
