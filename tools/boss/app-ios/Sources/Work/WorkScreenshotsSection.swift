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
    let currentRevisionSeq: Int?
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
                                currentRevisionSeq: currentRevisionSeq,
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
        .id("work-screenshots")
    }
}

private struct WorkScreenshotPreview: View {
    private static let baseSlot = CGSize(width: 132, height: 150)
    private static let accessibilitySlot = CGSize(width: 220, height: 210)
    private static let maxPixelSize = 540

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    let currentRevisionSeq: Int?
    let screenshot: WorkScreenshot
    let onOpen: () -> Void
    @State private var model: WorkScreenshotImageModel

    init(
        currentRevisionSeq: Int?,
        screenshot: WorkScreenshot,
        board: WorkBoardViewModel,
        onOpen: @escaping () -> Void
    ) {
        self.currentRevisionSeq = currentRevisionSeq
        self.screenshot = screenshot
        self.onOpen = onOpen
        _model = State(initialValue: WorkScreenshotImageModel(screenshot: screenshot, board: board))
    }

    private var slot: CGSize {
        dynamicTypeSize.isAccessibilitySize ? Self.accessibilitySlot : Self.baseSlot
    }

    private var isAccessibilitySize: Bool {
        dynamicTypeSize.isAccessibilitySize
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            thumbnail
                .frame(width: slot.width, height: slot.height)
                .background(Color.secondary.opacity(0.10))
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .contentShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                .onTapGesture(perform: onOpen)
            if let revision = screenshot.revisionLabel(currentRevisionSeq: currentRevisionSeq) {
                Text(revision)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(isAccessibilitySize ? 3 : 1)
            }
            Text(screenshot.displayTitle)
                .font(.caption)
                .lineLimit(isAccessibilitySize ? 4 : 2)
                .frame(width: slot.width, alignment: .leading)
        }
        .frame(width: slot.width, alignment: .leading)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(screenshot.accessibilityLabel)
        .accessibilityValue(accessibilityValue)
        .accessibilityAddTraits(.isButton)
        .accessibilityAction(named: "Open") { onOpen() }
        .accessibilityAction(named: "Retry") {
            if canRetry { model.retry() }
        }
        .onAppear { model.start() }
        .onDisappear { model.cancel() }
    }

    private var canRetry: Bool {
        switch model.state {
        case .failed, .offline: true
        default: false
        }
    }

    private var accessibilityValue: String {
        var parts: [String] = []
        if let revision = screenshot.revisionLabel(currentRevisionSeq: currentRevisionSeq) {
            parts.append(revision)
        }
        switch model.state {
        case .idle, .loading: parts.append("Loading")
        case .loaded: break
        case .failed(let message): parts.append("Failed: \(message)")
        case .offline: parts.append("Offline")
        case .removed(let reclaimedAt):
            if let date = FriendlyDate.dateOnly(reclaimedAt) {
                parts.append("Removed \(date)")
            } else {
                parts.append("Removed")
            }
        }
        return parts.joined(separator: ", ")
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
                        .lineLimit(isAccessibilitySize ? 2 : 1)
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
            Button(action: model.retry) {
                VStack(spacing: 6) {
                    Image(systemName: "wifi.slash")
                        .font(.title2)
                    Text("Offline")
                        .font(.caption)
                    Text("Retry")
                        .font(.caption2)
                }
                .foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
        case .idle, .loading:
            ProgressView()
                .controlSize(.small)
        }
    }
}