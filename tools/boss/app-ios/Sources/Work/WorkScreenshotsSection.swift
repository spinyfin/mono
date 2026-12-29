import BossFriendlyDate
import BossScreenshotOrdering
import SwiftUI

/// Shared Mac/phone ordering: explicitly captioned before/after pairs sit
/// together, before first; unrelated evidence keeps the engine's order.
enum WorkScreenshotOrdering {
    static func arrange(_ screenshots: [WorkScreenshot]) -> [WorkScreenshot] {
        ScreenshotOrdering.arrange(screenshots) { $0.caption }
    }
}

/// Horizontal strip of screenshot previews. Each row loads only when the
/// lazy stack instantiates it and cancels when it leaves the screen.
struct WorkScreenshotsSection: View {
    let rootID: String
    let screenshots: [WorkScreenshot]
    let board: WorkBoardViewModel
    let onOpen: (Int) -> Void

    @Environment(\.simulatorCaptureFlags) private var captureFlags

    var body: some View {
        Section {
            ScrollViewReader { proxy in
                ScrollView(.horizontal, showsIndicators: false) {
                    LazyHStack(alignment: .top, spacing: 12) {
                        ForEach(Array(screenshots.enumerated()), id: \.element.id) { index, screenshot in
                            WorkScreenshotPreview(
                                rootID: rootID,
                                screenshot: screenshot,
                                board: board
                            ) {
                                onOpen(index)
                            }
                            .id(screenshot.id)
                        }
                    }
                    .padding(.horizontal, 4)
                }
                .task {
                    guard captureFlags.scrollScreenshots else { return }
                    for screenshot in screenshots {
                        withAnimation(.easeInOut(duration: 0.2)) {
                            proxy.scrollTo(screenshot.id, anchor: .center)
                        }
                        try? await Task.sleep(for: .milliseconds(300))
                        if Task.isCancelled { return }
                    }
                }
            }
            .listRowInsets(EdgeInsets(top: 4, leading: 12, bottom: 8, trailing: 12))
        } header: {
            Text("Screenshots (\(screenshots.count))")
        }
    }
}

private struct WorkScreenshotPreview: View {
    private static let slot = CGSize(width: 132, height: 150)
    private static let maxPixelSize = 540

    let rootID: String
    let screenshot: WorkScreenshot
    let onOpen: () -> Void
    @State private var model: WorkScreenshotImageModel

    init(
        rootID: String,
        screenshot: WorkScreenshot,
        board: WorkBoardViewModel,
        onOpen: @escaping () -> Void
    ) {
        self.rootID = rootID
        self.screenshot = screenshot
        self.onOpen = onOpen
        _model = State(initialValue: WorkScreenshotImageModel(screenshot: screenshot, board: board))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            thumbnail
                .frame(width: Self.slot.width, height: Self.slot.height)
                .background(Color.secondary.opacity(0.10))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .contentShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .onTapGesture(perform: onOpen)
            if let revision = screenshot.revisionLabel(rootID: rootID) {
                Text(revision)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Text(screenshot.displayTitle)
                .font(.caption)
                .lineLimit(2)
                .frame(width: Self.slot.width, alignment: .leading)
        }
        .frame(width: Self.slot.width, alignment: .leading)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(screenshot.accessibilityLabel)
        .accessibilityAddTraits(.isButton)
        .accessibilityAction(named: "Open") { onOpen() }
        .onAppear { model.start() }
        .onDisappear { model.cancel() }
    }

    @ViewBuilder private var thumbnail: some View {
        switch model.state {
        case .loaded(let data):
            DecodedImage(data: data, maxPixelSize: Self.maxPixelSize)
        case .removed(let reclaimedAt):
            VStack(spacing: 6) {
                Image(systemName: "trash")
                    .font(.title2)
                    .foregroundStyle(.secondary)
                Text("Removed")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let date = FriendlyDate.dateOnly(reclaimedAt) {
                    Text(date)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
        case .failed:
            Button(action: model.retry) {
                VStack(spacing: 6) {
                    Image(systemName: "photo.badge.exclamationmark")
                        .font(.title2)
                    Text("Retry")
                        .font(.caption)
                }
                .foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
        case .offline:
            VStack(spacing: 6) {
                Image(systemName: "wifi.slash")
                    .font(.title2)
                    .foregroundStyle(.secondary)
                Text("Offline")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        case .idle, .loading:
            ProgressView()
                .controlSize(.small)
        }
    }

    }