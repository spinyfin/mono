import Foundation
import ImageIO
import UniformTypeIdentifiers

/// HEIF is an input format only. Re-encoding pixels applies orientation and
/// deliberately carries no source metadata (including GPS) into the output.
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

    static func convert(_ data: Data) -> (data: Data, extensionName: String)? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = properties[kCGImagePropertyPixelWidth] as? Int,
              let height = properties[kCGImagePropertyPixelHeight] as? Int,
              let image = CGImageSourceCreateThumbnailAtIndex(source, 0, [
                  kCGImageSourceCreateThumbnailFromImageAlways: true,
                  kCGImageSourceCreateThumbnailWithTransform: true,
                  kCGImageSourceThumbnailMaxPixelSize: max(width, height),
              ] as CFDictionary)
        else { return nil }
        // The orientation transform can add an opaque alpha channel. Choose
        // the encoding from the source metadata rather than that pixel layout.
        let alpha = properties[kCGImagePropertyHasAlpha] as? Bool == true
        let type: UTType = alpha ? .png : .jpeg
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil) else {
            return nil
        }
        CGImageDestinationAddImage(destination, image, [kCGImageDestinationLossyCompressionQuality: 0.9] as CFDictionary)
        guard CGImageDestinationFinalize(destination) else { return nil }
        return (output as Data, alpha ? "png" : "jpg")
    }
}

extension CoordinatorChatImageStaging {
    static func stageHEIF(_ data: Data?, filename: String) -> CoordinatorChatDraftAttachment {
        let directory = stagingDirectory()
        if let data, let converted = CoordinatorChatHEIF.convert(data) {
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
