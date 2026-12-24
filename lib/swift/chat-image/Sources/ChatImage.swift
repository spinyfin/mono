import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// The engine's image limits (`engine/coordinator-chat/src/images.rs`), which
/// derive from the model API. The engine still enforces them.
public enum ChatImageLimits {
    /// Raw bytes of one image (5 MB once base64 encoded).
    public static let maxBytes = 3_750_000
    /// Raw bytes of all images in one message.
    public static let maxTotalBytes = 15_000_000
    public static let maxCount = 8
    public static let maxDimension = 8_000
}

/// What an image's header says, read without decoding its pixels.
public struct ChatImageHeader: Sendable {
    public let type: UTType
    /// Stored pixel size, before any orientation is applied.
    public let width: Int
    public let height: Int
    public let hasAlpha: Bool

    public var longEdge: Int { max(width, height) }
    /// The engine takes only PNG and JPEG.
    public var isAcceptedFormat: Bool { type == .png || type == .jpeg }

    public init?(data: Data) {
        self.init(source: CGImageSourceCreateWithData(data as CFData, nil))
    }

    public init?(url: URL) {
        self.init(source: CGImageSourceCreateWithURL(url as CFURL, nil))
    }

    init?(source: CGImageSource?) {
        guard let source,
              let identifier = CGImageSourceGetType(source),
              let type = UTType(identifier as String),
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = properties[kCGImagePropertyPixelWidth] as? Int,
              let height = properties[kCGImagePropertyPixelHeight] as? Int
        else { return nil }
        self.type = type
        self.width = width
        self.height = height
        hasAlpha = properties[kCGImagePropertyHasAlpha] as? Bool == true
    }
}

/// Re-encodes an image the engine does not take (HEIC, mostly).
public enum ChatImageConverter {
    public struct Output: Sendable {
        public let data: Data
        public let mimeType: String
        public let extensionName: String
    }

    /// PNG when the source has alpha, otherwise JPEG at `quality`. Re-encoding
    /// pixels applies orientation and deliberately carries no source metadata
    /// (including GPS) into the output.
    public static func convert(_ data: Data, quality: Double = 0.9) -> Output? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
              let header = ChatImageHeader(source: source),
              let image = CGImageSourceCreateThumbnailAtIndex(source, 0, [
                  kCGImageSourceCreateThumbnailFromImageAlways: true,
                  kCGImageSourceCreateThumbnailWithTransform: true,
                  kCGImageSourceThumbnailMaxPixelSize: header.longEdge,
              ] as CFDictionary)
        else { return nil }
        // The orientation transform can add an opaque alpha channel. Choose
        // the encoding from the source metadata rather than that pixel layout.
        let type: UTType = header.hasAlpha ? .png : .jpeg
        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil) else {
            return nil
        }
        CGImageDestinationAddImage(
            destination, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
        guard CGImageDestinationFinalize(destination) else { return nil }
        return Output(
            data: output as Data,
            mimeType: header.hasAlpha ? "image/png" : "image/jpeg",
            extensionName: header.hasAlpha ? "png" : "jpg")
    }
}
