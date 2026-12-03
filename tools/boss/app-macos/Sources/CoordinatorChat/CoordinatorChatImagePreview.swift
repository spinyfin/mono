import AppKit
import ImageIO
import QuickLookUI
import SwiftUI
import UniformTypeIdentifiers

/// Quick Look needs a recognizable extension; stored generation blobs use `.image`.
/// Copies preserve the original bytes and are removed when the preview closes.
final class CoordinatorChatPreviewFiles {
    let urls: [URL]
    let selectedIndex: Int
    private let directory: URL

    init?(urls sources: [URL], selected: URL) {
        guard sources.contains(selected),
              FileManager.default.isReadableFile(atPath: selected.path) else { return nil }
        let directory = CoordinatorChatImageStaging.writableRoot()
            .appendingPathComponent("boss-chat-preview-\(UUID().uuidString)", isDirectory: true)
        do {
            try FileManager.default.createDirectory(
                at: directory, withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            var copies: [URL] = []
            var selectedIndex: Int?
            for (index, source) in sources.enumerated() {
                guard let image = CGImageSourceCreateWithURL(source as CFURL, nil),
                      let type = CGImageSourceGetType(image),
                      let ext = UTType(type as String)?.preferredFilenameExtension else { continue }
                let copy = directory.appendingPathComponent("Image \(index + 1).\(ext)")
                do {
                    try FileManager.default.copyItem(at: source, to: copy)
                } catch {
                    if source == selected { throw error }
                    continue
                }
                if source == selected { selectedIndex = copies.count }
                copies.append(copy)
            }
            guard let selectedIndex else {
                try? FileManager.default.removeItem(at: directory)
                return nil
            }
            self.directory = directory
            self.urls = copies
            self.selectedIndex = selectedIndex
        } catch {
            try? FileManager.default.removeItem(at: directory)
            return nil
        }
    }

    deinit {
        try? FileManager.default.removeItem(at: directory)
    }
}

/// A responder in the thumbnail's window owns the shared native preview panel.
@MainActor
final class CoordinatorChatImagePreview: NSView, @MainActor QLPreviewPanelDataSource, @MainActor QLPreviewPanelDelegate {
    private var files: CoordinatorChatPreviewFiles?
    private weak var previousResponder: NSResponder?

    override var acceptsFirstResponder: Bool { true }

    func open(urls: [URL], selected: URL) -> Bool {
        guard let files = CoordinatorChatPreviewFiles(urls: urls, selected: selected),
              let window, let panel = QLPreviewPanel.shared() else { return false }
        self.files = files
        if window.firstResponder !== self { previousResponder = window.firstResponder }
        guard window.makeFirstResponder(self) else {
            self.files = nil
            return false
        }
        panel.updateController()
        panel.reloadData()
        panel.currentPreviewItemIndex = files.selectedIndex
        panel.makeKeyAndOrderFront(nil)
        return true
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool { true }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = self
            panel.delegate = self
        }
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = nil
            panel.delegate = nil
            files = nil
        }
    }

    func windowWillClose(_ notification: Notification) {
        files = nil
        if window?.firstResponder === self {
            window?.makeFirstResponder(previousResponder)
        }
    }

    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int { files?.urls.count ?? 0 }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> (any QLPreviewItem)! {
        guard let files, files.urls.indices.contains(index) else { return nil }
        return files.urls[index] as NSURL
    }

    func previewPanel(_ panel: QLPreviewPanel!, handle event: NSEvent!) -> Bool {
        guard event.type == .keyDown, event.keyCode == 49 || event.keyCode == 53 else { return false }
        panel.close()
        return true
    }
}

private struct CoordinatorChatPreviewAnchor: NSViewRepresentable {
    let preview: CoordinatorChatImagePreview
    func makeNSView(context: Context) -> CoordinatorChatImagePreview { preview }
    func updateNSView(_ nsView: CoordinatorChatImagePreview, context: Context) {}

    static func dismantleNSView(_ nsView: CoordinatorChatImagePreview, coordinator: ()) {
        if QLPreviewPanel.sharedPreviewPanelExists(), let panel = QLPreviewPanel.shared(),
           panel.dataSource === nsView {
            panel.close()
        }
    }
}

struct CoordinatorChatPreviewThumbnail: View {
    let url: URL
    let urls: [URL]
    var slot: CGFloat = 48
    @State private var preview = CoordinatorChatImagePreview()
    @State private var unavailable = false

    var body: some View {
        VStack(spacing: 3) {
            Button {
                unavailable = !preview.open(urls: urls, selected: url)
            } label: {
                CoordinatorChatImageThumbnail(url: url, slot: slot)
                    .overlay {
                        if unavailable {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(.orange)
                                .padding(4)
                                .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 4))
                        }
                    }
            }
            .buttonStyle(.plain)
            .help(unavailable ? "Image unavailable. It may have been removed." : "View full-size image")
            .accessibilityLabel(unavailable ? "Image unavailable" : "View full-size image")
            .onHover { hovering in
                if hovering { NSCursor.pointingHand.push() } else { NSCursor.pop() }
            }
            .background(CoordinatorChatPreviewAnchor(preview: preview))
            if unavailable {
                Text("Image unavailable")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
        }
        .onChange(of: url) { _, _ in unavailable = false }
    }
}
