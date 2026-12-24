import SwiftUI

enum ShellTab: Hashable, Sendable {
    case chat, inProgress, ready
}

/// Tab shell shown after this iPhone is paired. The work lists fill in later;
/// the chat, banner and session sheet are live now.
struct RootShellView: View {
    @Bindable var model: AppModel
    @Environment(\.simulatorCaptureFlags) private var captureFlags
    @State private var showingSession = false
    @State private var tab: ShellTab = .chat

    var body: some View {
        VStack(spacing: 0) {
            header
            TabView(selection: $tab) {
                chatTab
                    .tabItem { Label("Chat", systemImage: "bubble.left.and.bubble.right") }
                    .tag(ShellTab.chat)

                placeholder(
                    title: "In progress",
                    detail: "Work currently in progress will appear here."
                )
                .tabItem { Label("In Progress", systemImage: "circle.dotted") }
                .tag(ShellTab.inProgress)

                placeholder(
                    title: "Ready to merge",
                    detail: "Work that is ready to merge will appear here."
                )
                .tabItem { Label("Ready", systemImage: "checkmark.circle") }
                .tag(ShellTab.ready)
            }
        }
        .sheet(isPresented: $showingSession) {
            DeviceSessionSheet(model: model)
        }
        .onAppear {
            tab = captureFlags.selectedTab
            if captureFlags.presentSessionSheet {
                showingSession = true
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
            IOSCoordinatorChatView(chat: chat, products: model.engineStatus?.products ?? [])
                // A new pairing is a new conversation, with none of the old state.
                .id(ObjectIdentifier(chat))
        } else {
            ProgressView()
        }
    }

    private func placeholder(title: String, detail: String) -> some View {
        NavigationStack {
            ContentUnavailableView(title, systemImage: "text.page", description: Text(detail))
                .navigationTitle(title)
        }
    }
}
