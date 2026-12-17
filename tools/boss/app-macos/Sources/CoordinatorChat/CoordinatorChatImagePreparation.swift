import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// Shrinks staged images so a message fits the engine's limits instead of
/// being refused. Only file IO and ImageIO, so it runs off the main thread.
///
/// The byte and dimension limits are the engine's
/// (`engine/coordinator-chat/src/images.rs`), which derive from the model API.
/// The engine still enforces them; this only gets images under them.
struct CoordinatorChatImagePreparer: Sendable {
    /// Raw bytes of one image (5 MB once base64 encoded).
    var maxImageBytes = 3_750_000
    /// Raw bytes of all images in one message.
    var maxTotalBytes = 15_000_000
    var maxDimension = 8000
    /// Long edge of a resized image. Above the 1568 px that standard-resolution
    /// models downscale to, and close to what high-resolution models keep of a
    /// 4:3 photo, so resizing costs little legibility. A 4032 px phone photo
    /// is roughly halved.
    var targetLongEdge = 2000
    /// Tried in order. Nothing lower: text must stay readable.
    var qualities: [Double] = [0.85, 0.75]

    struct Output: Sendable {
        /// Same order and ids as the input; resized entries name new files.
        var attachments: [CoordinatorChatDraftAttachment]
        /// Indices that still keep the message over a limit.
        var oversized: [Int]
    }

    private struct Measurement {
        var bytes: Int
        var longEdge: Int
        /// False for a readable image in a format the engine does not accept.
        var isAcceptedFormat: Bool
    }

    /// Cheap enough for the main thread: file sizes and image headers only.
    func needsPreparation(_ attachments: [CoordinatorChatDraftAttachment]) -> Bool {
        let measured = attachments.map { measure($0.fileURL) }
        return measured.contains(where: isUnacceptable) || total(measured) > maxTotalBytes
    }

    func prepare(_ attachments: [CoordinatorChatDraftAttachment]) -> Output {
        var prepared = attachments
        var measured = attachments.map { measure($0.fileURL) }
        guard !attachments.isEmpty else { return Output(attachments: [], oversized: []) }
        let share = min(maxImageBytes, maxTotalBytes / attachments.count)
        var resized = Set<Int>()

        func resize(_ index: Int) {
            resized.insert(index)
            guard let replacement = reencode(prepared[index], fitting: share) else { return }
            let after = measure(replacement.fileURL)
            if after.bytes < measured[index].bytes || isUnacceptable(measured[index]) {
                prepared[index] = replacement
                measured[index] = after
            } else {
                CoordinatorChatImageStaging.removeIfStaged([replacement])
            }
        }

        // Images the engine would refuse on their own.
        for index in measured.indices where isUnacceptable(measured[index]) {
            resize(index)
        }
        // Then, largest first, only as many more as the message total needs.
        for index in measured.indices.sorted(by: { measured[$0].bytes > measured[$1].bytes }) {
            guard total(measured) > maxTotalBytes else { break }
            if !resized.contains(index),
               measured[index].longEdge > targetLongEdge || measured[index].bytes > share {
                resize(index)
            }
        }

        let overTotal = total(measured) > maxTotalBytes
        let oversized = measured.indices.filter {
            measured[$0].bytes > maxImageBytes || measured[$0].longEdge > maxDimension
                || (overTotal && measured[$0].bytes > share)
        }
        return Output(attachments: prepared, oversized: oversized)
    }

    private func total(_ measured: [Measurement]) -> Int {
        measured.reduce(0) { $0 + $1.bytes }
    }

    private func isUnacceptable(_ image: Measurement) -> Bool {
        image.bytes > maxImageBytes || image.longEdge > maxDimension || !image.isAcceptedFormat
    }

    /// A missing or unreadable file is left for the engine to report.
    private func measure(_ url: URL) -> Measurement {
        let bytes = (try? url.resourceValues(forKeys: [.fileSizeKey]))?.fileSize ?? 0
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
              let identifier = CGImageSourceGetType(source) as String?,
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = properties[kCGImagePropertyPixelWidth] as? Int,
              let height = properties[kCGImagePropertyPixelHeight] as? Int
        else { return Measurement(bytes: bytes, longEdge: 0, isAcceptedFormat: true) }
        let accepted = identifier == UTType.jpeg.identifier || identifier == UTType.png.identifier
        return Measurement(bytes: bytes, longEdge: max(width, height), isAcceptedFormat: accepted)
    }

    /// Writes an upright, metadata-free JPEG copy no longer than
    /// `targetLongEdge`, or nil when the source cannot be decoded.
    private func reencode(
        _ attachment: CoordinatorChatDraftAttachment,
        fitting budget: Int
    ) -> CoordinatorChatDraftAttachment? {
        guard let source = CGImageSourceCreateWithURL(attachment.fileURL as CFURL, nil),
              let thumbnail = CGImageSourceCreateThumbnailAtIndex(source, 0, [
                  kCGImageSourceCreateThumbnailFromImageAlways: true,
                  kCGImageSourceCreateThumbnailWithTransform: true,
                  kCGImageSourceThumbnailMaxPixelSize: targetLongEdge,
              ] as CFDictionary),
              let image = Self.opaque(thumbnail)
        else { return nil }
        var encoded = Data()
        for quality in qualities {
            let output = NSMutableData()
            guard let destination = CGImageDestinationCreateWithData(
                output, UTType.jpeg.identifier as CFString, 1, nil
            ) else { return nil }
            CGImageDestinationAddImage(
                destination, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary
            )
            guard CGImageDestinationFinalize(destination) else { return nil }
            encoded = output as Data
            if encoded.count <= budget { break }
        }
        let name = (attachment.filename as NSString).deletingPathExtension + ".jpg"
        let url = CoordinatorChatImageStaging.stagingDirectory().appendingPathComponent(name)
        do {
            try encoded.write(to: url, options: .atomic)
        } catch {
            return nil
        }
        return CoordinatorChatDraftAttachment(id: attachment.id, fileURL: url, filename: name, isStaged: true)
    }

    /// JPEG has no alpha; put transparent pixels on white rather than black so
    /// dark text stays visible.
    private static func opaque(_ image: CGImage) -> CGImage? {
        switch image.alphaInfo {
        case .none, .noneSkipFirst, .noneSkipLast:
            return image
        default:
            break
        }
        guard let space = CGColorSpace(name: CGColorSpace.sRGB),
              let context = CGContext(
                  data: nil, width: image.width, height: image.height, bitsPerComponent: 8,
                  bytesPerRow: 0, space: space, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
              )
        else { return nil }
        let bounds = CGRect(x: 0, y: 0, width: image.width, height: image.height)
        context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
        context.fill(bounds)
        context.draw(image, in: bounds)
        return context.makeImage()
    }
}
