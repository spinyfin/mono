import BossChatPresentation
import BossClientKit
import BossClientProtocol
import SwiftUI

/// The chat tab: the instance pill, the conversation and the composer.
struct IOSCoordinatorChatView: View {
    let chat: CoordinatorChatViewModel
    let products: [Boss_Client_V1_ProductSummary]
    var board: WorkBoardViewModel?
    var onAskCoordinator: (String) -> Void = { _ in }
    @State private var taskReference: String?
    @State private var linkedCard: Boss_Client_V1_NavigatorCard?
    @State private var linkMessage: String?
    @State private var preview: ChatImagePreview?
    @State private var showsBackgroundAgents = false
    @Environment(\.simulatorCaptureFlags) private var captureFlags

    private var runningAgentsSummary: ChatRunningAgentsSummary {
        ChatRunningAgentsSummary(state: chat.store.projection.state)
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                InstancePickerMenu(chat: chat)
                Spacer(minLength: 8)
                if chat.canClearChat {
                    ChatActionsMenu(chat: chat)
                }
                if !products.isEmpty {
                    HistoryProductMenu(chat: chat, products: products)
                }
            }
            .padding(.horizontal)
            .padding(.vertical, 6)
            if runningAgentsSummary.label != nil || showsBackgroundAgents {
                ChatRunningAgentsButton(
                    summary: runningAgentsSummary,
                    isPresented: $showsBackgroundAgents)
                    .padding(.horizontal)
                    .padding(.bottom, 6)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            if let error = chat.clearError {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .padding(.horizontal)
                    .padding(.bottom, 6)
            }
            Divider()
            ChatTimelineView(chat: chat) { preview = ChatImagePreview(data: $0) }
                // A different conversation starts at its own end.
                .id(chat.selected)
            Divider()
            ChatComposerView(chat: chat)
        }
        .environment(\.openURL, OpenURLAction { url in
            guard let id = ChatTaskDestination.taskReference(from: url) else {
                return .systemAction
            }
            taskReference = id
            return .handled
        })
        .sheet(item: $linkedCard) { card in
            if let board {
                WorkItemDetailSheet(card: card, board: board, onAskCoordinator: { prompt in
                    linkedCard = nil
                    onAskCoordinator(prompt)
                })
            }
        }
        .alert("Can't open item", isPresented: Binding(
            get: { linkMessage != nil }, set: { if !$0 { linkMessage = nil } }
        )) {
            Button("OK", role: .cancel) { linkMessage = nil }
        } message: {
            Text(linkMessage ?? "")
        }
        .task(id: taskReference) {
            guard let taskReference else { return }
            await openTask(taskReference)
            if self.taskReference == taskReference { self.taskReference = nil }
        }
        .chatImagePreview($preview)
        .sheet(isPresented: $showsBackgroundAgents) {
            ChatBackgroundAgentsSheet(items: chat.store.projection.items, state: chat.store.projection.state)
        }
        .task {
            chat.activate()
            if let id = captureFlags.chatTaskReference {
                try? await Task.sleep(for: .seconds(1))
                taskReference = id
            }
            if captureFlags.presentBackgroundAgentsSheet {
                showsBackgroundAgents = true
            }
        }
    }

    private func openTask(_ id: String) async {
        guard let product = ChatTaskDestination.product(for: id, in: products) else {
            linkMessage = ChatTaskDestination.missingProductMessage(in: products)
            return
        }
        do {
            let cards = try await board?.chatNavigatorCards(productID: product.productID) ?? []
            try Task.checkCancellation()
            switch ChatTaskDestination.resolve(id, products: products, cards: cards) {
            case .card(let card): linkedCard = card
            case .unavailable: linkMessage = "This item isn't available on the phone yet."
            case .unknownProduct: linkMessage = ChatTaskDestination.missingProductMessage(in: products)
            }
        } catch {
            if !Task.isCancelled { linkMessage = "Couldn't load this item. Please try again." }
        }
    }
}

/// Actions on the conversation as a whole.
private struct ChatActionsMenu: View {
    let chat: CoordinatorChatViewModel

    var body: some View {
        Menu {
            // Hides messages only; the coordinator keeps its memory and work.
            Button("Clear chat", systemImage: "eraser") { chat.clearChat() }
        } label: {
            Image(systemName: "ellipsis.circle")
                .font(.body)
                .padding(4)
        }
        .accessibilityLabel("Chat actions")
        .accessibilityIdentifier("chat-actions")
    }
}

private struct ChatTimelineView: View {
    let chat: CoordinatorChatViewModel
    let openImage: (Data) -> Void
    @State private var followsTail = true
    @State private var newestRequest = 0
    @State private var metrics = ChatContentMetrics()
    @State private var imageViewport = ChatImageViewport()
    #if targetEnvironment(simulator)
    @Environment(\.openURL) private var timelineOpenURL
    #endif

    var body: some View {
        scroller
            .onChange(of: chat.needsHistoryProbe, initial: true) { _, needed in
                if needed { chat.loadOlder() }
            }
            .onChange(of: chat.store.status == .live) { _, live in
                if live { Task { await chat.refreshClearSupport() } }
            }
    }

    @ViewBuilder private var scroller: some View {
        #if os(iOS)
        ZStack(alignment: .bottomTrailing) {
            ChatStableScrollView(
                rowIDs: chat.rows.filter { $0.content != .sessionStarted }.map(\.id),
                pendingCount: chat.pendingMessages.count,
                loadOlder: chat.historyError == nil && chat.store.status == .live
                    ? { chat.loadOlder() } : nil,
                followsTail: $followsTail,
                newestRequest: newestRequest,
                metrics: metrics,
                imageViewport: imageViewport
            ) {
                timeline
            }
            if !followsTail {
                Button {
                    newestRequest += 1
                } label: {
                    Image(systemName: "arrow.down.circle.fill")
                        .font(.system(size: 34))
                        .symbolRenderingMode(.palette)
                        .foregroundStyle(.white, Color.accentColor)
                        .background(.background, in: .circle)
                }
                .padding(12)
                .accessibilityLabel("Return to newest message")
                .accessibilityIdentifier("chat-return-to-newest")
            }
        }
        .onChange(of: chat.echoedMessageIDs) { chat.pruneOutbox() }
        #else
        ScrollView { timeline }
        #endif
    }

    private var timeline: some View {
        VStack(alignment: .leading, spacing: 12) {
            historyHeader
            ForEach(chat.rows) { row in
                ChatTimelineRowView(
                    row: row, chat: chat, imageViewport: imageViewport, openImage: openImage)
            }
            ForEach(chat.pendingMessages) { message in
                PendingMessageView(message: message, chat: chat)
            }
            ConversationStatusView(chat: chat)
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .coordinateSpace(.named(ChatTimelineCoordinate.name))
        .fixedSize(horizontal: false, vertical: true)
        .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { height in
            metrics.update(height: height)
        }
        #if targetEnvironment(simulator)
        .task {
            if ProcessInfo.processInfo.arguments.contains("--capture-task-link-probe") {
                try? await Task.sleep(for: .seconds(2))
                let url = URL(string: "boss-work-item://reveal/mono/T" + "1609")!
                await ChatTaskLinkProbe.run(openURL: timelineOpenURL, url: url)
            }
        }
        #endif
    }

    @ViewBuilder private var historyHeader: some View {
        VStack(spacing: 4) {
            if chat.historyLoading {
                ProgressView()
            } else if let error = chat.historyError {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                Button("Try again") { chat.loadOlder() }
            } else if chat.history.isExhausted {
                if !chat.canShowEarlierMessages {
                    Text("Start of history")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            } else if chat.store.status == .live {
                Button("Load earlier messages") { chat.loadOlder() }
                    .font(.footnote)
            }
            if chat.canShowEarlierMessages {
                Button("Show earlier messages", systemImage: "arrow.uturn.backward") {
                    chat.showEarlierMessages()
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("chat-show-earlier")
            }
        }
        .frame(maxWidth: .infinity)
    }
}

/// A message sent from this phone that the conversation does not show yet.
private struct PendingMessageView: View {
    let message: CoordinatorChatViewModel.OutboxMessage
    let chat: CoordinatorChatViewModel

    var body: some View {
        VStack(alignment: .trailing, spacing: 4) {
            VStack(alignment: .trailing, spacing: 4) {
                if !message.text.isEmpty {
                    Text(message.text)
                }
                if !message.attachments.isEmpty {
                    Label("\(message.attachments.count)", systemImage: "photo")
                        .font(.caption)
                }
            }
            .padding(10)
            .background(Color.accentColor.opacity(0.08), in: .rect(cornerRadius: 14))
            switch message.state {
            case .sending:
                note("Sending…")
            case .sent:
                note("Sent")
            case .failed(let reason):
                Text("Not sent: \(reason)")
                    .font(.caption)
                    .foregroundStyle(.red)
                HStack {
                    Button("Retry") { chat.retry(message.id) }
                    Button("Delete", role: .destructive) { chat.discard(message.id) }
                }
                .font(.caption)
            }
        }
        .frame(maxWidth: .infinity, alignment: .trailing)
        .padding(.leading, 40)
    }

    private func note(_ text: String) -> some View {
        Text(text)
            .font(.caption2)
            .foregroundStyle(.secondary)
    }
}

/// How the stream and the coordinator are doing, under the newest row.
private struct ConversationStatusView: View {
    let chat: CoordinatorChatViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            stream
            if chat.store.status == .live {
                coordinator
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder private var stream: some View {
        switch chat.store.status {
        case .idle, .connecting:
            progress(chat.store.projection.items.isEmpty ? "Loading conversation…" : "Reconnecting…")
        case .live:
            if chat.store.projection.items.isEmpty && chat.pendingMessages.isEmpty {
                Text("No messages yet. Say something to the coordinator.")
            }
        case .unauthorized:
            Text("This iPhone cannot use this coordinator.")
        case .upgradeRequired(let message):
            Text(message.isEmpty ? "Update Boss to keep chatting." : message)
        case .failed(let message):
            Text("Chat stopped: \(message)")
            Button("Retry") { chat.resume() }
        }
    }

    @ViewBuilder private var coordinator: some View {
        let state = chat.store.projection.state
        switch state.phase {
        case .starting, .initializing:
            progress("Starting the coordinator…")
        case .working:
            stoppableRow(status: "Working…", showProgress: true)
        case .waitingForPermission:
            stoppableRow(status: "Waiting for your permission", showProgress: false)
        case .failed:
            Text(state.failureMessage.isEmpty ? "The coordinator failed." : state.failureMessage)
                .foregroundStyle(.red)
        case .idle, .unspecified, .UNRECOGNIZED:
            EmptyView()
        }
    }

    private func stoppableRow(status: String, showProgress: Bool) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                if showProgress {
                    progress(status)
                } else {
                    Text(status)
                }
                Spacer(minLength: 8)
                stopControl
            }
            if case .failed(let message) = chat.stopState {
                Text("Could not stop: \(message)")
                    .foregroundStyle(.red)
            }
        }
    }

    @ViewBuilder private var stopControl: some View {
        if chat.isStopping {
            HStack(spacing: 4) {
                ProgressView().controlSize(.small)
                Text("Stopping…")
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Stopping coordinator turn")
        } else if chat.canStopTurn {
            Button {
                chat.stopTurn()
            } label: {
                Label("Stop", systemImage: "stop.circle.fill")
                    .labelStyle(.titleAndIcon)
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .accessibilityLabel("Stop coordinator turn")
        }
    }

    private func progress(_ text: String) -> some View {
        HStack(spacing: 6) {
            ProgressView().controlSize(.small)
            Text(text)
        }
    }
}
