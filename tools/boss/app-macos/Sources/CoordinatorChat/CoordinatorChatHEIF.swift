import BossChatImage
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// HEIF is an input format only; `ChatImageConverter` re-encodes it without
/// source metadata.
enum CoordinatorChatHEIF {
    static let types: [UTType] = [.heic, .heif]

    static func isHEIF(_ url: URL) -> Bool {
        if let type = UTType(filenameExtension: url.pathExtension), types.contains(where: { type.conforms(to: $0) }) {
            return true
        }
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
              let identifier = CGImageSourceGetType(source), let type = UTType(identifier as String)
        else { return false }
        return types.contains { type.conforms(to: $0) }
    }
}

extension CoordinatorChatImageStaging {
    static func stageHEIF(_ data: Data?, filename: String) -> CoordinatorChatDraftAttachment {
        let directory = stagingDirectory()
        if let data, let converted = ChatImageConverter.convert(data) {
            let name = (filename as NSString).deletingPathExtension + "." + converted.extensionName
            let destination = directory.appendingPathComponent(name)
            do {
                try converted.data.write(to: destination, options: .atomic)
                return CoordinatorChatDraftAttachment(
                    id: UUID().uuidString, fileURL: destination, filename: name, isStaged: true
                )
            } catch { /* The chip below reports encoding and staging failures alike. */ }
        }
        // Use an empty private placeholder, never a raw HEIF path, even on failure.
        let destination = directory.appendingPathComponent(filename)
        return CoordinatorChatDraftAttachment(
            id: UUID().uuidString, fileURL: destination, filename: filename,
            isStaged: true, rejection: .conversionFailed
        )
    }
}
