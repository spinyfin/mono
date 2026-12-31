import AppKit
import SwiftUI

/// Renders the real coordinator composer, and the pending row above it, with
/// large photo attachments.
@MainActor
enum CoordinatorChatComposerComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-composer",
        summary: "Coordinator composer with large photo attachments",
        defaultSize: CGSize(width: 760, height: 260),
        states: ["attached", "sending", "still-too-large", "text-checking"],
        makeView: { context in
            let model = CoordinatorChatModel()
            model.loadFixture(items: [])
            var attachments = try (1...4).map { try photo(number: $0) }
            var text = "What is the error on this console?"
            var outgoing: [CoordinatorChatOutgoingMessage] = []
            var draft = text
            switch context.state {
            case "sending":
                outgoing = [CoordinatorChatOutgoingMessage(
                    clientMessageId: "capture", text: text, status: .pending, attachments: attachments
                )]
                draft = ""
                attachments = []
            case "still-too-large":
                attachments[1].rejection = .stillTooLarge
            case "text-checking":
                text = "Teh quikc brown fox jumpd over the lazy dog.\nwww.example.com 555-123-4567 1+2="
                draft = text
            default:
                break
            }
            model.loadSendFixture(draft: draft, draftAttachments: attachments, outgoing: outgoing)
            return AnyView(VStack(spacing: 8) {
                Spacer(minLength: 0)
                ForEach(model.outgoing) { message in
                    CoordinatorChatOutgoingRow(message: message, onRetry: {}, onEdit: {}, onDismiss: {})
                        .padding(.horizontal, 10)
                }
                CoordinatorChatComposer(model: model)
            }
            .frame(width: context.size.width, height: context.size.height))
        }
    )

    private static func photo(number: Int) throws -> CoordinatorChatDraftAttachment {
        let size = NSSize(width: 400, height: 300)
        let image = NSImage(size: size, flipped: true) { rect in
            NSColor.black.setFill()
            rect.fill()
            for line in 0..<14 {
                ("$ make deploy  # screen \(number) line \(line)" as NSString).draw(
                    at: NSPoint(x: 12, y: 10 + line * 20),
                    withAttributes: [
                        .font: NSFont.monospacedSystemFont(ofSize: 14, weight: .regular),
                        .foregroundColor: NSColor.green,
                    ]
                )
            }
            return true
        }
        let name = "IMG_204\(number).jpg"
        let url = CoordinatorChatImageStaging.stagingDirectory().appendingPathComponent(name)
        guard let tiff = image.tiffRepresentation,
              let data = NSBitmapImageRep(data: tiff)?.representation(using: .jpeg, properties: [:])
        else { throw CocoaError(.fileWriteUnknown) }
        try data.write(to: url)
        return CoordinatorChatDraftAttachment(id: "photo-\(number)", fileURL: url, filename: name, isStaged: true)
    }
}
