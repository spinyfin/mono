import BossClientProtocol
import BossFriendlyDate
import Foundation
import SwiftUI

struct ChatTimelineRowView: View {
    let row: ChatRow
    let chat: CoordinatorChatViewModel
    let imageViewport: ChatImageViewport
    let openImage: (Data) -> Void

    var body: some View {
        switch row.content {
        case .message(let message):
            ChatMessageRowView(
                message: message, row: row, chat: chat,
                imageViewport: imageViewport, openImage: openImage)
        case .tool(let tool):
            ChatToolRowView(tool: tool)
        case .agent(let agent):
            ChatAgentRowView(agent: agent)
        case .notice(let notice):
            ChatNoticeRowView(notice: notice)
        case .permission(let request):
            PermissionCardView(request: request, row: row, chat: chat)
        case .turnEnded(let boundary):
            if let note = ChatTimeline.turnNote(boundary) {
                Label(note.text, systemImage: note.isError ? "exclamationmark.triangle" : "stop.circle")
                    .font(.caption)
                    .foregroundStyle(note.isError ? Color.red : Color.secondary)
            }
        case .sessionStarted:
            sessionDivider
        case .unsupported:
            Label(
                "Unsupported chat activity — update Boss iOS to view details",
                systemImage: "questionmark.square.dashed"
            )
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }

    private var sessionDivider: some View {
        HStack {
            VStack { Divider() }
            Text(row.timestampMs > 0 ? "Session · \(ChatDates.label(row.timestampMs))" : "Earlier session")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize()
            VStack { Divider() }
        }
    }
}

enum ChatDates {
    static func label(_ timestampMs: UInt64) -> String {
        FriendlyDate.format(Date(timeIntervalSince1970: Double(timestampMs) / 1000))
    }
}

private struct ChatMessageRowView: View {
    let message: ChatMessageRow
    let row: ChatRow
    let chat: CoordinatorChatViewModel
    let imageViewport: ChatImageViewport
    let openImage: (Data) -> Void
    @State private var showsFullMessage = false
    @Environment(\.simulatorCaptureFlags) private var captureFlags

    var body: some View {
        content
            .sheet(isPresented: $showsFullMessage) {
                ChatLargeMessageSheet(text: message.text, title: message.largeMessage?.title ?? "Full message", author: author)
            }
            .task {
                if captureFlags.presentLargeMessage, message.largeMessage?.title == "Handoff updated" {
                    showsFullMessage = true
                }
            }
    }

    @ViewBuilder private var content: some View {
        switch message.role {
        case .user:
            VStack(alignment: .trailing, spacing: 4) {
                images
                if !message.text.isEmpty {
                    Text(message.text)
                        .textSelection(.enabled)
                        .padding(10)
                        .background(Color.accentColor.opacity(0.15), in: .rect(cornerRadius: 14))
                }
                timestamp
            }
            .frame(maxWidth: .infinity, alignment: .trailing)
            .padding(.leading, 40)
        case .coordinator:
            VStack(alignment: .leading, spacing: 4) {
                reply
                timestamp
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        case .engine, .peer, .unspecified, .UNRECOGNIZED:
            // Never drawn as something the person holding the phone said.
            VStack(alignment: .leading, spacing: 4) {
                Text(author)
                    .font(.caption.bold())
                    .foregroundStyle(.secondary)
                if let document = message.largeMessage {
                    Button { showsFullMessage = true } label: {
                        HStack {
                            VStack(alignment: .leading, spacing: 6) {
                                Text(document.title).font(.body.weight(.medium)).lineLimit(2)
                                Label("Open full message", systemImage: "doc.text")
                                    .font(.subheadline)
                            }
                            Spacer(minLength: 8)
                            Image(systemName: "chevron.right")
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("chat-open-full-message")
                    images
                } else {
                    reply
                }
                timestamp
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 12))
        }
    }

    @ViewBuilder private var reply: some View {
        if !message.text.isEmpty {
            ChatMarkdownText(text: message.text, linksTasks: true).equatable()
        }
        images
        if message.isStreaming {
            ProgressView()
                .controlSize(.small)
                .accessibilityLabel("Replying")
        }
    }

    private var author: String { message.author }

    @ViewBuilder private var images: some View {
        ForEach(message.images, id: \.imageID) { image in
            ChatImageThumbnail(
                chat: chat,
                image: image,
                key: .init(instanceID: chat.instanceID, generationID: row.generationID, imageID: image.imageID),
                viewport: imageViewport,
                openImage: openImage)
        }
    }

    @ViewBuilder private var timestamp: some View {
        if row.timestampMs > 0 {
            Text(ChatDates.label(row.timestampMs))
                .font(.caption2)
                .foregroundStyle(.secondary)
        }
    }
}

private struct ChatImageThumbnail: View {
    private static let maxSide: CGFloat = 220
    private static let preloadMargin: CGFloat = 240

    private struct LoadRequest: Equatable {
        let key: CoordinatorChatViewModel.ImageKey
        let isNearViewport: Bool
    }

    let chat: CoordinatorChatViewModel
    let image: Boss_Client_V1_ChatImage
    let key: CoordinatorChatViewModel.ImageKey
    let viewport: ChatImageViewport
    let openImage: (Data) -> Void
    @State private var frame: CGRect = .zero

    private var isNearViewport: Bool {
        guard frame != .zero, viewport.rect != .zero else { return false }
        return frame.insetBy(dx: 0, dy: -Self.preloadMargin).intersects(viewport.rect)
    }

    private var slot: CGSize {
        let width = CGFloat(image.pixelWidth)
        let height = CGFloat(image.pixelHeight)
        guard width > 0, height > 0 else {
            return CGSize(width: Self.maxSide, height: Self.maxSide)
        }
        let scale = min(Self.maxSide / width, Self.maxSide / height)
        return CGSize(
            width: max(44, (width * scale).rounded()),
            height: max(44, (height * scale).rounded()))
    }

    var body: some View {
        Group {
            switch chat.imageState(key) {
            case .loaded(let data):
                Button {
                    openImage(data)
                } label: {
                    DecodedImage(data: data, maxPixelSize: 660)
                        .clipShape(.rect(cornerRadius: 10))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Open image")
            case .failed:
                Button {
                    chat.loadImage(key)
                } label: {
                    Label("Image unavailable", systemImage: "photo.badge.exclamationmark")
                        .font(.caption)
                }
            case .loading, nil:
                ProgressView()
            }
        }
        .frame(width: slot.width, height: slot.height)
        .background {
            Color.clear
                .onGeometryChange(for: CGRect.self) {
                    $0.frame(in: .named(ChatTimelineCoordinate.name))
                } action: { newFrame in
                    if frame != newFrame { frame = newFrame }
                }
        }
        // Keyed by both, because a recreated generation can reuse this view for
        // a new image and a near-viewport thumbnail should load only once.
        .task(id: LoadRequest(key: key, isNearViewport: isNearViewport)) {
            guard isNearViewport else { return }
            _ = chat.loadImage(key)
        }
    }
}
