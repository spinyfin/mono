import BossFriendlyDate
import SwiftUI

struct ScreenshotViewerPresentation: Identifiable, Equatable {
    let id = UUID()
    let startIndex: Int
}

/// Full-screen paged viewer for a task's screenshot evidence.
struct ScreenshotViewerView: View {
    let rootID: String
    let screenshots: [WorkScreenshot]
    let board: WorkBoardViewModel

    @Environment(\.dismiss) private var dismiss
    @State private var selection: Int
    @State private var shareItem: ShareableScreenshot?
    @State private var isPreparingShare = false
    @State private var shareError: String?

    init(
        rootID: String,
        screenshots: [WorkScreenshot],
        startIndex: Int,
        board: WorkBoardViewModel
    ) {
        self.rootID = rootID
        self.screenshots = screenshots
        self.board = board
        _selection = State(initialValue: min(max(startIndex, 0), max(screenshots.count - 1, 0)))
    }

    var body: some View {
        NavigationStack {
            ZStack {
                Color.black.ignoresSafeArea()
                TabView(selection: $selection) {
                    ForEach(Array(screenshots.enumerated()), id: \.element.id) { index, screenshot in
                        ScreenshotViewerPage(screenshot: screenshot, board: board)
                            .tag(index)
                    }
                }
#if os(iOS)
                .tabViewStyle(.page(indexDisplayMode: .never))
#endif
            }
            .navigationTitle("Screenshots")
#if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            .toolbarBackground(.visible, for: .navigationBar)
            .toolbarColorScheme(.dark, for: .navigationBar)
#endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                ToolbarItem(placement: .primaryAction) {
                    shareButton
                }
            }
            .safeAreaInset(edge: .bottom) { captionBar }
            .alert("Couldn’t Share", isPresented: shareAlertBinding) {
                Button("OK") { shareError = nil }
            } message: {
                Text(shareError ?? "")
            }
        }
    }

    private var shareAlertBinding: Binding<Bool> {
        Binding(
            get: { shareError != nil },
            set: { if !$0 { shareError = nil } }
        )
    }

    private var selectedScreenshot: WorkScreenshot? {
        screenshots.indices.contains(selection) ? screenshots[selection] : nil
    }

    private var captionBar: some View {
        VStack(alignment: .leading, spacing: 4) {
            if let screenshot = selectedScreenshot {
                if let revision = screenshot.revisionLabel(rootID: rootID) {
                    Label(revision, systemImage: "clock")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Text(screenshot.displayTitle)
                    .font(.callout)
                    .lineLimit(3)
                Text("\(selection + 1) of \(screenshots.count)")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .background(.ultraThinMaterial)
    }

    @ViewBuilder private var shareButton: some View {
        if let screenshot = selectedScreenshot, !screenshot.isRemoved {
#if os(iOS)
            Button {
                Task { await prepareShare(screenshot) }
            } label: {
                Image(systemName: "square.and.arrow.up")
            }
            .accessibilityLabel("Share or save screenshot")
            .disabled(isPreparingShare)
            .sheet(item: $shareItem) { payload in
                ScreenshotActivityView(url: payload.url)
            }
#else
            Button("Share or Save") {}
#endif
        } else {
            Button {
            } label: {
                Image(systemName: "square.and.arrow.up")
            }
            .disabled(true)
        }
    }

    private func prepareShare(_ screenshot: WorkScreenshot) async {
        isPreparingShare = true
        defer { isPreparingShare = false }
        do {
            let data = try await board.loadScreenshotData(for: screenshot)
            guard let item = ShareableScreenshot(data: data, mediaType: screenshot.mediaType) else {
                shareError = "The screenshot could not be prepared for sharing."
                return
            }
            shareItem = item
        } catch {
            shareError = WorkPresentation.describe(error)
        }
    }
}

private struct ScreenshotViewerPage: View {
    let screenshot: WorkScreenshot
    @State private var model: WorkScreenshotImageModel
    @State private var scale: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1

    init(
        screenshot: WorkScreenshot,
        board: WorkBoardViewModel
    ) {
        self.screenshot = screenshot
        _model = State(initialValue: WorkScreenshotImageModel(screenshot: screenshot, board: board))
    }

    var body: some View {
        GeometryReader { geometry in
            ScrollView([.horizontal, .vertical]) {
                content
                    .frame(
                        width: geometry.size.width * clamped(scale * pinch),
                        height: geometry.size.height * clamped(scale * pinch)
                    )
            }
            .scrollDisabled(scale * pinch <= 1)
            .gesture(
                MagnifyGesture()
                    .updating($pinch) { value, state, _ in state = value.magnification }
                    .onEnded { value in scale = clamped(scale * value.magnification) }
            )
        }
        .onAppear { model.start() }
        .onDisappear { model.cancel() }
    }

    @ViewBuilder private var content: some View {
        switch model.state {
        case .loaded(let data):
            DecodedImage(data: data, maxPixelSize: 4096)
                .onTapGesture(count: 2) {
                    withAnimation(.easeInOut(duration: 0.2)) {
                        scale = scale > 1 ? 1 : 2.5
                    }
                }
        case .removed(let reclaimedAt):
            stateMessage(
                systemImage: "trash",
                text: Self.removedDescription(reclaimedAt)
            )
        case .failed(let message):
            VStack(spacing: 12) {
                stateMessage(systemImage: "photo.badge.exclamationmark", text: message)
                Button("Retry", action: model.retry)
                    .buttonStyle(.bordered)
            }
        case .offline:
            stateMessage(systemImage: "wifi.slash", text: "Offline")
        case .idle, .loading:
            ProgressView()
                .controlSize(.large)
                .tint(.white)
        }
    }

    private func stateMessage(systemImage: String, text: String) -> some View {
        VStack(spacing: 12) {
            Image(systemName: systemImage)
                .font(.largeTitle)
            Text(text)
                .font(.callout)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 24)
        }
        .foregroundStyle(.white)
    }

    private func clamped(_ value: CGFloat) -> CGFloat {
        min(max(value, 1), 5)
    }

    private static func removedDescription(_ raw: String) -> String {
        if let date = FriendlyDate.format(raw) {
            return "This screenshot was removed by retention on \(date)."
        }
        return "This screenshot was removed by retention."
    }
}

private struct ShareableScreenshot: Identifiable {
    let id = UUID()
    let url: URL

    init?(data: Data, mediaType: String) {
        let fileExtension = mediaType == "jpeg" ? "jpg" : "png"
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("BossScreenshot-\(id.uuidString)")
            .appendingPathExtension(fileExtension)
        do {
            try data.write(to: url, options: .atomic)
        } catch {
            return nil
        }
        self.url = url
    }
}

#if os(iOS)
private struct ScreenshotActivityView: UIViewControllerRepresentable {
    let url: URL

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: [url], applicationActivities: nil)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}
#endif
extension View {
    @ViewBuilder
    func screenshotViewer(
        item: Binding<ScreenshotViewerPresentation?>,
        rootID: String,
        screenshots: [WorkScreenshot],
        board: WorkBoardViewModel
    ) -> some View {
#if os(iOS)
        fullScreenCover(item: item) { presentation in
            ScreenshotViewerView(
                rootID: rootID,
                screenshots: screenshots,
                startIndex: presentation.startIndex,
                board: board
            )
        }
#else
        sheet(item: item) { presentation in
            ScreenshotViewerView(
                rootID: rootID,
                screenshots: screenshots,
                startIndex: presentation.startIndex,
                board: board
            )
        }
#endif
    }
}
