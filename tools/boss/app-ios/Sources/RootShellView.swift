import BossClientProtocol
import SwiftUI

enum ShellTab: Hashable, Sendable {
    case chat, inProgress, ready, merging
}

/// Tab shell shown after this iPhone is paired: coordinator chat, read-only
/// In Progress, Review (Needs Attention + Ready to Merge), and Merging lists,
/// banner and session sheet.
struct RootShellView: View {
    @Bindable var model: AppModel
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var showingSession = false
    @State private var tab: ShellTab = .chat
    @State private var captureWorkItem: Boss_Client_V1_NavigatorCard?

    var body: some View {
        VStack(spacing: 0) {
            header
            TabView(selection: $tab) {
                chatTab
                    .tabItem { Label("Chat", systemImage: "bubble.left.and.bubble.right") }
                    .tag(ShellTab.chat)

                inProgressTab
                    .tabItem { Label("In Progress", systemImage: "circle.dotted") }
                    .tag(ShellTab.inProgress)

                readyTab
                    .tabItem { Label("Review", systemImage: "checkmark.circle") }
                    .tag(ShellTab.ready)

                mergingTab
                    .tabItem { Label("Merging", systemImage: "arrow.triangle.merge") }
                    .tag(ShellTab.merging)
            }
        }
        .sheet(isPresented: $showingSession) {
            DeviceSessionSheet(model: model)
        }
        .sheet(item: $captureWorkItem) { card in
            if let board = model.board {
                WorkItemDetailSheet(
                    card: card,
                    board: board,
                    onAskCoordinator: askCoordinator
                )
                .preferredColorScheme(captureFlags.colorScheme)
                .captureDynamicType(captureFlags.dynamicTypeSize)
            }
        }
        .onAppear {
            tab = captureFlags.selectedTab
            if captureFlags.presentSessionSheet {
                showingSession = true
            }
        }
        .task(id: captureFlags.presentWorkItemRootID) {
            guard let rootID = captureFlags.presentWorkItemRootID else { return }
            let deadline = ContinuousClock.now + .seconds(2)
            while ContinuousClock.now < deadline {
                if let board = model.board {
                    let cards = board.needsAttentionCards + board.readyCards + board.workingCards + board.mergingCards
                    if let card = cards.first(where: { $0.rootID == rootID }) {
                        captureWorkItem = card
                        return
                    }
                }
                try? await Task.sleep(for: .milliseconds(20))
            }
        }
    }

    private var header: some View {
        VStack(spacing: 0) {
            HStack {
                Text(model.credentials?.engineName ?? "Boss")
                    .font(.headline)
                    .lineLimit(1)
                Spacer()
                Button {
                    showingSession = true
                } label: {
                    Label("Session", systemImage: "laptopcomputer")
                }
                .accessibilityLabel("Engine session")
            }
            .padding(.horizontal)
            .padding(.top, 8)
            ConnectionBannerView(banner: model.banner)
        }
    }

    @ViewBuilder private var chatTab: some View {
        if let chat = model.chat {
            IOSCoordinatorChatView(
                chat: chat, products: model.boardProducts ?? [],
                board: model.board, onAskCoordinator: askCoordinator)
                // A new pairing is a new conversation, with none of the old state.
                .id(ObjectIdentifier(chat))
        } else {
            ProgressView()
        }
    }

    @ViewBuilder private var inProgressTab: some View {
        if let board = model.board {
            InProgressListView(
                board: board,
                products: model.boardProducts ?? [],
                onAskCoordinator: askCoordinator
            )
            .id(ObjectIdentifier(board))
        } else {
            ProgressView()
        }
    }

    @ViewBuilder private var readyTab: some View {
        if let board = model.board {
            ReadyToMergeListView(
                board: board,
                products: model.boardProducts ?? [],
                onAskCoordinator: askCoordinator
            )
            .id(ObjectIdentifier(board))
        } else {
            ProgressView()
        }
    }

    @ViewBuilder private var mergingTab: some View {
        if let board = model.board {
            MergingListView(
                board: board,
                products: model.boardProducts ?? [],
                onAskCoordinator: askCoordinator
            )
            .id(ObjectIdentifier(board))
        } else {
            ProgressView()
        }
    }

    private func askCoordinator(_ prompt: String) {
        model.chat?.prefillDraft(prompt)
        tab = .chat
    }
}
