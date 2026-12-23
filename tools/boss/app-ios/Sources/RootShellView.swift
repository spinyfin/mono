import SwiftUI

/// Tab shell shown after this iPhone is paired. Chat and the work lists
/// fill in later; the banner and session sheet are live now.
struct RootShellView: View {
    @Bindable var model: AppModel
    @State private var showingSession = false

    var body: some View {
        VStack(spacing: 0) {
            header
            TabView {
                placeholder(
                    title: "Coordinator chat",
                    detail: "Talk to the coordinator here once this iPhone is connected."
                )
                .tabItem { Label("Chat", systemImage: "bubble.left.and.bubble.right") }

                placeholder(
                    title: "In progress",
                    detail: "Work currently in progress will appear here."
                )
                .tabItem { Label("In Progress", systemImage: "circle.dotted") }

                placeholder(
                    title: "Ready to merge",
                    detail: "Work that is ready to merge will appear here."
                )
                .tabItem { Label("Ready", systemImage: "checkmark.circle") }
            }
        }
        .sheet(isPresented: $showingSession) {
            DeviceSessionSheet(model: model)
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

    private func placeholder(title: String, detail: String) -> some View {
        NavigationStack {
            ContentUnavailableView(title, systemImage: "text.page", description: Text(detail))
                .navigationTitle(title)
        }
    }
}
