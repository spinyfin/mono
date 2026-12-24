import BossChatImage
import Foundation

struct ChatAttachment: Identifiable, Equatable, Sendable {
    let id: UUID
    let data: Data
    let mimeType: String
    let filename: String
    /// Why this image cannot be sent, whatever it is sent with.
    var problem: String?
}

enum ChatAttachmentPreparer {
    /// Lower than the converter's default: an oversize photo is refused here,
    /// not resized.
    private static let jpegQuality = 0.85

    /// The engine takes only PNG and JPEG, so anything else is converted. The
    /// engine rejects rather than resizes, so the composer says so before
    /// anything is uploaded.
    static func prepare(_ data: Data, id: UUID = UUID()) -> ChatAttachment {
        let stem = "image-\(id.uuidString.prefix(8).lowercased())"
        func unreadable() -> ChatAttachment {
            ChatAttachment(
                id: id, data: data, mimeType: "image/jpeg", filename: "\(stem).jpg",
                problem: "Unsupported image")
        }
        guard let header = ChatImageHeader(data: data) else { return unreadable() }

        var attachment: ChatAttachment
        switch header.type {
        case .png:
            attachment = ChatAttachment(id: id, data: data, mimeType: "image/png", filename: "\(stem).png")
        case .jpeg:
            attachment = ChatAttachment(id: id, data: data, mimeType: "image/jpeg", filename: "\(stem).jpg")
        default:
            guard let converted = ChatImageConverter.convert(data, quality: jpegQuality) else {
                return unreadable()
            }
            attachment = ChatAttachment(
                id: id, data: converted.data, mimeType: converted.mimeType,
                filename: "\(stem).\(converted.extensionName)")
        }
        if attachment.data.count > ChatImageLimits.maxBytes {
            attachment.problem = "Larger than 3.75 MB"
        } else if header.longEdge > ChatImageLimits.maxDimension {
            attachment.problem = "Larger than 8000 px"
        }
        return attachment
    }

    /// Problems by attachment id, counting the limits on a message as a whole.
    static func problems(_ attachments: [ChatAttachment]) -> [UUID: String] {
        var problems: [UUID: String] = [:]
        var total = 0
        for (index, attachment) in attachments.enumerated() {
            total += attachment.data.count
            if let problem = attachment.problem {
                problems[attachment.id] = problem
            } else if index >= ChatImageLimits.maxCount {
                problems[attachment.id] = "Only 8 images per message"
            } else if total > ChatImageLimits.maxTotalBytes {
                problems[attachment.id] = "Images exceed 15 MB together"
            }
        }
        return problems
    }

    /// Reads the engine's `image attachments rejected: <index>:<reason>; …`
    /// into reasons by image index; `nil` for any other error.
    static func rejections(in message: String) -> [Int: String]? {
        let prefix = "image attachments rejected: "
        guard message.hasPrefix(prefix) else { return nil }
        var reasons: [Int: String] = [:]
        for part in message.dropFirst(prefix.count).components(separatedBy: "; ") {
            let fields = part.split(separator: ":", maxSplits: 1)
            guard fields.count == 2, let index = Int(fields[0]) else { continue }
            let reason = fields[1]
            reasons[index] =
                if reason.hasPrefix("TooManyAttachments") {
                    "Only 8 images per message"
                } else if reason.hasPrefix("TotalTooLarge") {
                    "Images exceed 15 MB together"
                } else if reason.hasPrefix("TooLarge") {
                    "Larger than 3.75 MB"
                } else if reason.hasPrefix("InvalidDimensions") {
                    "Larger than 8000 px"
                } else {
                    "Unsupported image"
                }
        }
        return reasons.isEmpty ? nil : reasons
    }
}
