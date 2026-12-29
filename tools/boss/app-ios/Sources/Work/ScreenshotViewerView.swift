import BossFriendlyDate
import SwiftUI

struct ScreenshotViewerPresentation: Identifiable, Equatable {
    let id = UUID()
    let startIndex: Int
}

/// Full-screen paged viewer for a task's screenshot evidence.
struct ScreenshotViewerView: View {
    let currentRevisionSeq: Int?
    let screenshots: [WorkScreenshot]
    let board: WorkBoardViewModel

    @Environment(\.dismiss) private var dismiss
    @State private var selection: Int
    @State private var shareItem: ShareableScreenshot?
    @State private var shareSession = ScreenshotShareSession()
    @State private var isPreparingShare = false
    @State private var shareError: String?

    init(
        currentRevisionSeq: Int?,
        screenshots: [WorkScreenshot],
        startIndex: Int,
        board: WorkBoardViewModel
    ) {
        self.currentRevisionSeq = currentRevisionSeq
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
                if let revision = screenshot.revisionLabel(currentRevisionSeq: currentRevisionSeq) {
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
            .sheet(item: $shareItem, onDismiss: {
                shareSession.cleanupPresentedFile()
            }) { payload in
                ScreenshotActivityView(url: payload.url, onComplete: {
                    shareSession.cleanupPresentedFile()
                })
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
            shareSession.present(item)
            shareItem = item
        } catch {
            shareError = WorkPresentation.describe(error)
        }
    }
}

private struct ScreenshotViewerPage: View {
    let screenshot: WorkScreenshot
    @State private var model: WorkScreenshotImageModel

    init(
        screenshot: WorkScreenshot,
        board: WorkBoardViewModel
    ) {
        self.screenshot = screenshot
        _model = State(initialValue: WorkScreenshotImageModel(screenshot: screenshot, board: board))
    }

    var body: some View {
        Group {
            switch model.state {
            case .loaded(let data):
                ZoomableImageView(data: data)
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
                VStack(spacing: 12) {
                    stateMessage(systemImage: "wifi.slash", text: "Offline")
                    Button("Retry", action: model.retry)
                        .buttonStyle(.bordered)
                }
            case .idle, .loading:
                ProgressView()
                    .controlSize(.large)
                    .tint(.white)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .onAppear { model.start() }
        .onDisappear { model.cancel() }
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

    private static func removedDescription(_ raw: String) -> String {
        if let date = FriendlyDate.format(raw) {
            return "This screenshot was removed by retention on \(date)."
        }
        return "This screenshot was removed by retention."
    }
}

/// Holds the on-disk share copy separately from the SwiftUI sheet item.
/// SwiftUI nils the item binding before `onDismiss` runs, so cleanup must
/// not read that binding.
final class ScreenshotShareSession {
    private var presentedFile: ShareableScreenshot?

    func present(_ file: ShareableScreenshot) {
        presentedFile?.cleanup()
        presentedFile = file
    }

    func cleanupPresentedFile() {
        presentedFile?.cleanup()
        presentedFile = nil
    }
}

struct ShareableScreenshot: Identifiable {
    static var temporaryDirectoryURL: URL {
        let base: URL
        if let env = ProcessInfo.processInfo.environment["TMPDIR"], !env.isEmpty {
            base = URL(fileURLWithPath: env, isDirectory: true)
        } else {
            base = FileManager.default.temporaryDirectory
        }
        return base.appendingPathComponent("BossScreenshotsShare", isDirectory: true)
    }

    let id = UUID()
    let url: URL

    init?(data: Data, mediaType: String, directory: URL = ShareableScreenshot.temporaryDirectoryURL) {
        let fileExtension = mediaType == "jpeg" ? "jpg" : "png"
        let url = directory
            .appendingPathComponent("BossScreenshot-\(id.uuidString)")
            .appendingPathExtension(fileExtension)
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try data.write(to: url, options: .atomic)
        } catch {
            return nil
        }
        self.url = url
    }

    func cleanup() {
        try? FileManager.default.removeItem(at: url)
    }

    static func clearTemporaryDirectory() {
        try? FileManager.default.removeItem(at: temporaryDirectoryURL)
    }
}

#if os(iOS)
private struct ScreenshotActivityView: UIViewControllerRepresentable {
    let url: URL
    var onComplete: () -> Void = {}

    final class Coordinator {
        let onComplete: () -> Void
        init(onComplete: @escaping () -> Void) {
            self.onComplete = onComplete
        }
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(onComplete: onComplete)
    }

    func makeUIViewController(context: Context) -> UIActivityViewController {
        let controller = UIActivityViewController(activityItems: [url], applicationActivities: nil)
        controller.completionWithItemsHandler = { [onComplete = context.coordinator.onComplete] _, _, _, _ in
            Task { @MainActor in
                onComplete()
            }
        }
        return controller
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}
#endif
extension View {
    @ViewBuilder
    func screenshotViewer(
        item: Binding<ScreenshotViewerPresentation?>,
        currentRevisionSeq: Int?,
        screenshots: [WorkScreenshot],
        board: WorkBoardViewModel
    ) -> some View {
#if os(iOS)
        fullScreenCover(item: item) { presentation in
            ScreenshotViewerView(
                currentRevisionSeq: currentRevisionSeq,
                screenshots: screenshots,
                startIndex: presentation.startIndex,
                board: board
            )
        }
#else
        sheet(item: item) { presentation in
            ScreenshotViewerView(
                currentRevisionSeq: currentRevisionSeq,
                screenshots: screenshots,
                startIndex: presentation.startIndex,
                board: board
            )
        }
#endif
    }
}
