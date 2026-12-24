import AppKit
import BossChatImage
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Wire types

/// A file the app names in a send. The engine validates and stores it.
struct CoordinatorChatSendAttachment: Equatable, Sendable {
    let path: String
}

/// An image stored beneath a coordinator generation directory.
struct CoordinatorChatMessageImage: Equatable, Sendable {
    let path: String
    let mimeType: String
    let filename: String?
    let byteLen: UInt64
    let pixelWidth: Int?
    let pixelHeight: Int?
}

/// Typed errors for inline composer feedback. No local paths are exposed.
enum CoordinatorChatAttachmentRejectionReason: Equatable, Sendable {
    case tooManyAttachments(maxAttachments: Int)
    case totalTooLarge(maxBytes: UInt64)
    case unknown
    case fileAccess
    case conversionFailed
    /// App-side: resizing could not bring the image under the limits.
    case stillTooLarge
    case notRegularFile
    case unsupportedFormat
    case tooLarge(maxBytes: UInt64)
    case invalidDimensions(maxDimension: Int)

    var chipMessage: String {
        switch self {
        case let .tooManyAttachments(maxAttachments):
            return "Too many images (max \(maxAttachments))."
        case let .totalTooLarge(maxBytes):
            return "These images together are too large (max \(Self.formatBytes(maxBytes)))."
        case .unknown:
            return "The coordinator couldn’t accept these images. Remove or replace them and try again."
        case .conversionFailed:
            return "Couldn’t convert this image. Remove it and try another file."
        case .stillTooLarge:
            return "Still too large after resizing."
        case .fileAccess:
            return "Couldn't read this image."
        case .notRegularFile:
            return "This isn't a regular file."
        case .unsupportedFormat:
            return "This image format isn't supported."
        case let .tooLarge(maxBytes):
            return "This image is too large (max \(Self.formatBytes(maxBytes)))."
        case let .invalidDimensions(maxDimension):
            return "This image is too large (max \(maxDimension) px)."
        }
    }

    static func formatBytes(_ bytes: UInt64) -> String {
        let formatter = ByteCountFormatter()
        formatter.allowedUnits = [.useKB, .useMB]
        formatter.countStyle = .file
        formatter.includesUnit = true
        return formatter.string(fromByteCount: Int64(clamping: bytes))
    }
}

/// One invalid attachment, identified by its index in the submitted list.
struct CoordinatorChatAttachmentRejection: Equatable, Sendable {
    let attachmentIndex: Int
    let reason: CoordinatorChatAttachmentRejectionReason
}

/// One image staged in the composer, or restored from a returned draft.
struct CoordinatorChatDraftAttachment: Identifiable, Equatable, Sendable {
    let id: String
    let fileURL: URL
    let filename: String
    /// True when this app wrote the file into its staging directory.
    var isStaged: Bool
    var rejection: CoordinatorChatAttachmentRejectionReason?

    var sendAttachment: CoordinatorChatSendAttachment {
        CoordinatorChatSendAttachment(path: fileURL.path)
    }
}

// MARK: - Generation image paths

/// Resolves stored coordinator-chat images under the generation directory.
///
/// Production: `<state_root>/coordinator-chat/<generation>/<relative path>`.
/// Isolated engines: `<socket-stem>.coordinator-chat/<generation>/…`, matching
/// the engine's `chat_generation_store_root` beside the tmux socket.
enum CoordinatorChatImagePaths {
    static let storeDirectoryName = "coordinator-chat"
    static let mediaDirectoryName = "coordinator-chat-media"
    static let maxAttachments = ChatImageLimits.maxCount

    static func storeRoot(
        isolatedSocketPath: String? = ProcessInfo.processInfo.environment["BOSS_SOCKET_PATH"],
        isIsolated: Bool = BossEnginePaths.isIsolatedInstance
    ) -> URL {
        if isIsolated, let sock = isolatedSocketPath, !sock.isEmpty {
            let url = URL(fileURLWithPath: sock)
            let stem = url.deletingPathExtension().lastPathComponent
            return url.deletingLastPathComponent()
                .appendingPathComponent("\(stem).\(storeDirectoryName)", isDirectory: true)
        }
        return LogViewerPaths.stateRoot().appendingPathComponent(storeDirectoryName, isDirectory: true)
    }

    /// Durable content-addressed media directory matching the engine's
    /// `coordinator_chat_media_root` beside `coordinator-chat`.
    static func mediaRoot(storeRoot: URL = storeRoot()) -> URL {
        let parent = storeRoot.deletingLastPathComponent()
        let name = storeRoot.lastPathComponent
        if name == storeDirectoryName {
            return parent.appendingPathComponent(mediaDirectoryName, isDirectory: true)
        }
        let suffix = ".\(storeDirectoryName)"
        if name.hasSuffix(suffix) {
            let prefix = String(name.dropLast(suffix.count))
            return parent.appendingPathComponent("\(prefix).\(mediaDirectoryName)", isDirectory: true)
        }
        return parent.appendingPathComponent("\(name)-media", isDirectory: true)
    }

    /// Absolute URL for a stored image. Accepts either durable
    /// `coordinator-chat-media/<filename>` or generation-local
    /// `images/<filename>` and rejects path traversal.
    static func fileURL(
        generation: String?,
        relativePath: String,
        storeRoot: URL = storeRoot()
    ) -> URL? {
        let parts = relativePath.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        guard parts.count == 2, parts.allSatisfy(isSafePathComponent) else { return nil }
        if parts[0] == mediaDirectoryName {
            return mediaRoot(storeRoot: storeRoot).appendingPathComponent(parts[1])
        }
        guard parts[0] == "images", let generation, isSafeGeneration(generation) else { return nil }
        return storeRoot
            .appendingPathComponent(generation, isDirectory: true)
            .appendingPathComponent(parts[0], isDirectory: true)
            .appendingPathComponent(parts[1])
    }

    static func draftAttachment(
        from image: CoordinatorChatMessageImage,
        generation: String?,
        storeRoot: URL = storeRoot()
    ) -> CoordinatorChatDraftAttachment? {
        guard let generation,
              let url = fileURL(generation: generation, relativePath: image.path, storeRoot: storeRoot)
        else { return nil }
        return CoordinatorChatDraftAttachment(
            id: UUID().uuidString,
            fileURL: url,
            filename: image.filename.flatMap { $0.isEmpty ? nil : $0 } ?? url.lastPathComponent,
            isStaged: false
        )
    }

    private static func isSafeGeneration(_ generation: String) -> Bool {
        !generation.isEmpty && isSafePathComponent(generation)
    }

    private static func isSafePathComponent(_ component: String) -> Bool {
        !component.isEmpty && component != "." && component != ".." && !component.contains("/")
    }
}

// MARK: - Staging

/// Writes pasted or dropped images to private files the send operation names.
enum CoordinatorChatImageStaging {
    static let directoryName = "boss-coordinator-chat-staging"

    static func ingest(from pasteboard: NSPasteboard, remaining: Int) -> [CoordinatorChatDraftAttachment] {
        guard remaining > 0 else { return [] }
        var attachments: [CoordinatorChatDraftAttachment] = []
        if let urls = fileURLs(on: pasteboard), !urls.isEmpty {
            for url in urls where attachments.count < remaining {
                if let attachment = stageCopy(of: url) {
                    attachments.append(attachment)
                }
            }
            return attachments
        }
        for type in CoordinatorChatHEIF.types {
            if let data = pasteboard.data(forType: NSPasteboard.PasteboardType(type.identifier)) {
                return [stageHEIF(data, filename: "pasted.heic")]
            }
        }
        if attachments.isEmpty, let image = NSImage(pasteboard: pasteboard) {
            if let attachment = stagePNG(image, filename: "pasted.png") {
                attachments.append(attachment)
            }
        }
        return attachments
    }

    static func containsImage(_ pasteboard: NSPasteboard) -> Bool {
        if let urls = fileURLs(on: pasteboard), !urls.isEmpty {
            return urls.contains(where: isImageFile)
        }
        return CoordinatorChatHEIF.types.contains {
            pasteboard.availableType(from: [NSPasteboard.PasteboardType($0.identifier)]) != nil
        }
            || NSImage(pasteboard: pasteboard) != nil
    }

    static func fileURLs(on pasteboard: NSPasteboard) -> [URL]? {
        pasteboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]
    }

    static func containsOnlyImageFiles(_ pasteboard: NSPasteboard) -> Bool {
        guard let urls = fileURLs(on: pasteboard), !urls.isEmpty else { return false }
        return urls.allSatisfy(isImageFile)
    }

    @MainActor
    static func ingest(providers: [NSItemProvider], remaining: Int) async -> [CoordinatorChatDraftAttachment] {
        guard remaining > 0 else { return [] }
        var attachments: [CoordinatorChatDraftAttachment] = []
        for provider in providers {
            if attachments.count >= remaining { break }
            if let url = await loadFileURL(from: provider) {
                if let attachment = stageCopy(of: url) {
                    attachments.append(attachment)
                }
                continue
            }
            if let type = CoordinatorChatHEIF.types.first(where: { provider.hasItemConformingToTypeIdentifier($0.identifier) }) {
                let data: Data? = await withCheckedContinuation { continuation in
                    _ = provider.loadDataRepresentation(forTypeIdentifier: type.identifier) { data, _ in
                        continuation.resume(returning: data)
                    }
                }
                attachments.append(stageHEIF(data, filename: "pasted.heic"))
                continue
            }
            if let image = await loadImage(from: provider),
               let attachment = stagePNG(image, filename: "pasted.png")
            {
                attachments.append(attachment)
            }
        }
        return attachments
    }

    static func removeIfStaged(_ attachments: [CoordinatorChatDraftAttachment]) {
        for attachment in attachments where attachment.isStaged {
            try? FileManager.default.removeItem(at: attachment.fileURL)
        }
    }

    static func stageCopy(of source: URL) -> CoordinatorChatDraftAttachment? {
        let url = source.standardizedFileURL
        guard isImageFile(url) else { return nil }
        let filename = url.lastPathComponent
        if CoordinatorChatHEIF.isHEIF(url) {
            return stageHEIF(try? Data(contentsOf: url), filename: filename)
        }
        let dest = stagingDirectory().appendingPathComponent(filename)
        do {
            try FileManager.default.copyItem(at: url, to: dest)
        } catch {
            return nil
        }
        return CoordinatorChatDraftAttachment(
            id: UUID().uuidString,
            fileURL: dest,
            filename: filename,
            isStaged: true
        )
    }

    static func stagePNG(_ image: NSImage, filename: String) -> CoordinatorChatDraftAttachment? {
        guard let data = pngData(from: image) else { return nil }
        let dest = stagingDirectory().appendingPathComponent(filename)
        do {
            try data.write(to: dest, options: .atomic)
        } catch {
            return nil
        }
        return CoordinatorChatDraftAttachment(
            id: UUID().uuidString,
            fileURL: dest,
            filename: filename,
            isStaged: true
        )
    }

    static func pngData(from image: NSImage) -> Data? {
        guard let tiff = image.tiffRepresentation,
              let rep = NSBitmapImageRep(data: tiff)
        else { return nil }
        return rep.representation(using: .png, properties: [:])
    }

    static func isImageFile(_ url: URL) -> Bool {
        let ext = url.pathExtension
        guard !ext.isEmpty, let type = UTType(filenameExtension: ext) else {
            return NSImage(contentsOf: url) != nil
        }
        return type.conforms(to: .image)
    }

    /// Tests write under `TEST_TMPDIR` (the sandbox's writable root). The
    /// running app uses the process temporary directory.
    static func writableRoot() -> URL {
        if let testTmp = ProcessInfo.processInfo.environment["TEST_TMPDIR"], !testTmp.isEmpty {
            return URL(fileURLWithPath: testTmp, isDirectory: true)
        }
        return FileManager.default.temporaryDirectory
    }

    static func stagingDirectory() -> URL {
        let dir = writableRoot().appendingPathComponent(directoryName, isDirectory: true)
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try? FileManager.default.createDirectory(
            at: dir,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        return dir
    }

    @MainActor
    private static func loadFileURL(from provider: NSItemProvider) async -> URL? {
        guard provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier),
              provider.canLoadObject(ofClass: NSURL.self) else { return nil }
        let path: String? = await withCheckedContinuation { continuation in
            _ = provider.loadObject(ofClass: NSURL.self) { object, _ in
                continuation.resume(returning: (object as? URL)?.path)
            }
        }
        return path.map { URL(fileURLWithPath: $0) }
    }

    @MainActor
    private static func loadImage(from provider: NSItemProvider) async -> NSImage? {
        guard provider.canLoadObject(ofClass: NSImage.self) else { return nil }
        let png: Data? = await withCheckedContinuation { continuation in
            _ = provider.loadObject(ofClass: NSImage.self) { object, _ in
                continuation.resume(returning: (object as? NSImage).flatMap(pngData(from:)))
            }
        }
        return png.flatMap(NSImage.init(data:))
    }
}

// MARK: - Views

/// Horizontal strip of composer chips, including inline rejection text.
struct CoordinatorChatAttachmentChipStrip: View {
    let attachments: [CoordinatorChatDraftAttachment]
    var onRemove: (String) -> Void

    var body: some View {
        if !attachments.isEmpty {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(alignment: .top, spacing: 8) {
                    ForEach(attachments) { attachment in
                        CoordinatorChatAttachmentChip(attachment: attachment, urls: attachments.map(\.fileURL)) {
                            onRemove(attachment.id)
                        }
                    }
                }
                .padding(.horizontal, 2)
            }
            .accessibilityIdentifier("coordinator-chat-attachment-chips")
        }
    }
}

private struct CoordinatorChatAttachmentChip: View {
    let attachment: CoordinatorChatDraftAttachment
    let urls: [URL]
    let onRemove: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                CoordinatorChatPreviewThumbnail(url: attachment.fileURL, urls: urls, slot: 36)
                Text(attachment.filename)
                    .font(.caption)
                    .lineLimit(1)
                    .frame(maxWidth: 120, alignment: .leading)
                Button(action: onRemove) {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .help("Remove image")
                .accessibilityLabel("Remove \(attachment.filename)")
            }
            if let rejection = attachment.rejection {
                Text(rejection.chipMessage)
                    .font(.caption2)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: 180, alignment: .leading)
                    .accessibilityIdentifier("coordinator-chat-attachment-rejection")
            }
        }
        .padding(6)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color(nsColor: .controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(
                    attachment.rejection == nil ? Color.secondary.opacity(0.25) : Color.red.opacity(0.7),
                    lineWidth: 1
                )
        )
        .accessibilityIdentifier("coordinator-chat-attachment-chip-\(attachment.id)")
    }
}

/// Thumbnails for a sent operator message, from stored generation files or
/// still-staged send files.
struct CoordinatorChatSentImageStrip: View {
    let urls: [URL]

    var body: some View {
        if !urls.isEmpty {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(Array(urls.enumerated()), id: \.offset) { _, url in
                        CoordinatorChatPreviewThumbnail(url: url, urls: urls)
                    }
                }
            }
            .accessibilityIdentifier("coordinator-chat-sent-images")
        }
    }
}

struct CoordinatorChatImageThumbnail: View {
    let url: URL
    var maxPixelSize: Int = 80
    var slot: CGFloat = 48

    var body: some View {
        Group {
            if let image = AttachmentImageCache.thumbnail(at: url, maxPixelSize: maxPixelSize) {
                Color.clear.overlay(
                    Image(nsImage: image)
                        .resizable()
                        .aspectRatio(contentMode: .fill)
                )
                .clipped()
            } else {
                Image(systemName: "photo")
                    .foregroundStyle(.secondary)
            }
        }
        .frame(width: slot, height: slot)
        .background(Color.secondary.opacity(0.1))
        .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
    }
}
