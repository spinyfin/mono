import CoreGraphics
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatImagePreparationTests: XCTestCase {
    func testFourLargePhotosAreResizedUnderTheLimitsAndSent() async throws {
        let photo = try noisePhoto()
        XCTAssertGreaterThanOrEqual(photo.count, 5_000_000)
        let attachments = try (0..<4).map { try stage(photo, named: "console-\($0).jpg") }
        let (model, sends) = makeLiveModel()
        model.draft = "what does this say?"
        model.draftAttachments = attachments

        XCTAssertTrue(model.submitDraft())
        XCTAssertEqual(model.draft, "")
        XCTAssertTrue(model.draftAttachments.isEmpty)
        XCTAssertEqual(model.outgoing.map(\.status), [.pending])
        XCTAssertTrue(model.hasUnsentDraft)
        XCTAssertTrue(sends.all.isEmpty, "nothing is sent before the images are resized")
        await model.attachmentPreparationTask?.value

        let sent = try XCTUnwrap(sends.all.first)
        XCTAssertEqual(sent.text, "what does this say?")
        XCTAssertEqual(sent.paths.count, 4)
        var total = 0
        for path in sent.paths {
            let data = try Data(contentsOf: URL(fileURLWithPath: path))
            total += data.count
            XCTAssertLessThanOrEqual(data.count, 3_750_000)
            let properties = try properties(of: data)
            XCTAssertEqual(properties[kCGImagePropertyPixelWidth] as? Int, 2000)
            XCTAssertEqual(properties[kCGImagePropertyPixelHeight] as? Int, 1500)
        }
        XCTAssertLessThanOrEqual(total, 15_000_000)
        XCTAssertEqual(model.outgoing.count, 1)
        for attachment in attachments {
            XCTAssertFalse(FileManager.default.fileExists(atPath: attachment.fileURL.path))
        }
    }

    func testImageStillOverTheLimitAfterResizingShowsAnErrorAndSendsNothing() async throws {
        let attachment = try stage(noisePhoto(), named: "dense.jpg")
        let (model, sends) = makeLiveModel()
        model.attachmentPreparer.maxImageBytes = 10_000
        model.draft = "look"
        model.draftAttachments = [attachment]

        XCTAssertTrue(model.submitDraft())
        await model.attachmentPreparationTask?.value

        XCTAssertTrue(sends.all.isEmpty)
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "look")
        XCTAssertEqual(model.draftAttachments.map(\.fileURL), [attachment.fileURL])
        XCTAssertEqual(model.draftAttachments.first?.rejection, .stillTooLarge)
        let message = try XCTUnwrap(model.draftAttachmentOversizeMessage)
        XCTAssertTrue(message.contains("dense.jpg"), message)
        XCTAssertTrue(FileManager.default.fileExists(atPath: attachment.fileURL.path))
    }

    func testNothingOvertakesAMessageWhoseImagesAreBeingPrepared() async throws {
        let attachment = try stage(noisePhoto(), named: "big.jpg")
        let (model, sends) = makeLiveModel()
        model.draft = "here is the photo"
        model.draftAttachments = [attachment]
        XCTAssertTrue(model.submitDraft())

        model.draft = "now fix what it shows"
        XCTAssertFalse(model.submitDraft())
        XCTAssertFalse(model.send(text: "an idea"))
        XCTAssertEqual(model.draft, "now fix what it shows")
        XCTAssertTrue(sends.all.isEmpty)
        await model.attachmentPreparationTask?.value

        XCTAssertTrue(model.submitDraft())
        XCTAssertEqual(sends.all.map(\.text), ["here is the photo", "now fix what it shows"])
    }

    func testStopReturnsAMessageStillBeingPreparedToTheComposer() async throws {
        let attachment = try stage(noisePhoto(), named: "big.jpg")
        defer { CoordinatorChatImageStaging.removeIfStaged([attachment]) }
        let (model, sends) = makeLiveModel()
        model.cancelTurn = { "cancel-1" }
        model.loadFixture(items: [], state: workingState())
        XCTAssertTrue(model.send(text: "start working"))
        model.draft = "look at this"
        model.draftAttachments = [attachment]
        XCTAssertTrue(model.submitDraft())
        let withdrawn = model.attachmentPreparationTask

        XCTAssertTrue(model.requestStop())

        XCTAssertEqual(model.draft, "look at this")
        XCTAssertEqual(model.draftAttachments.map(\.fileURL), [attachment.fileURL])
        XCTAssertEqual(model.outgoing.map(\.text), ["start working"])
        await withdrawn?.value
        XCTAssertEqual(sends.all.map(\.text), ["start working"])
        XCTAssertEqual(model.draft, "look at this")
        XCTAssertEqual(model.draftAttachments.map(\.fileURL), [attachment.fileURL])
        XCTAssertTrue(FileManager.default.fileExists(atPath: attachment.fileURL.path))
    }

    func testRemovingAnImageClearsTheStillTooLargeError() async throws {
        let photo = try noisePhoto()
        let attachments = try (0..<2).map { try stage(photo, named: "p\($0).jpg") }
        defer { CoordinatorChatImageStaging.removeIfStaged(attachments) }
        let (model, _) = makeLiveModel()
        model.attachmentPreparer.maxTotalBytes = 10_000
        model.draftAttachments = attachments
        XCTAssertTrue(model.submitDraft())
        await model.attachmentPreparationTask?.value
        XCTAssertNotNil(model.draftAttachmentOversizeMessage)

        model.removeDraftAttachment(id: attachments[0].id)

        XCTAssertNil(model.draftAttachmentOversizeMessage)
        XCTAssertEqual(model.draftAttachments.map(\.rejection), [nil])
    }

    func testImagesWithinTheLimitsAreSentUntouched() throws {
        let attachment = try stage(noisePhoto(width: 400, height: 300, padTo: 0), named: "small.jpg")
        let (model, sends) = makeLiveModel()
        model.draftAttachments = [attachment]

        XCTAssertTrue(model.submitDraft())
        XCTAssertEqual(sends.all.first?.paths, [attachment.fileURL.path])
    }

    func testTotalOverTheLimitResizesOnlyAsManyImagesAsNeeded() throws {
        let photo = try noisePhoto()
        let attachments = try (0..<3).map { try stage(photo, named: "p\($0).jpg") }
        defer { CoordinatorChatImageStaging.removeIfStaged(attachments) }
        var preparer = CoordinatorChatImagePreparer()
        preparer.maxImageBytes = photo.count
        preparer.maxTotalBytes = photo.count * 5 / 2

        let output = preparer.prepare(attachments)
        defer { CoordinatorChatImageStaging.removeIfStaged(output.attachments) }

        XCTAssertTrue(output.oversized.isEmpty)
        let originals = Set(attachments.map(\.fileURL))
        XCTAssertEqual(output.attachments.filter { originals.contains($0.fileURL) }.count, 2)
    }

    func testTransparentImageIsFlattenedOntoWhite() throws {
        let context = try XCTUnwrap(CGContext(
            data: nil, width: 64, height: 64, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ))
        let png = try encode(XCTUnwrap(context.makeImage()), as: .png, quality: 1)
        let attachment = try stage(png, named: "clear.png")
        var preparer = CoordinatorChatImagePreparer()
        preparer.maxImageBytes = png.count - 1

        let output = preparer.prepare([attachment])
        defer { CoordinatorChatImageStaging.removeIfStaged(output.attachments + [attachment]) }

        let prepared = try XCTUnwrap(output.attachments.first)
        XCTAssertEqual(prepared.filename, "clear.jpg")
        let source = try XCTUnwrap(CGImageSourceCreateWithURL(prepared.fileURL as CFURL, nil))
        let image = try XCTUnwrap(CGImageSourceCreateImageAtIndex(source, 0, nil))
        let pixel = try XCTUnwrap(NSBitmapImageRep(cgImage: image).colorAt(x: 32, y: 32))
        XCTAssertGreaterThan(pixel.redComponent, 0.95)
    }

    // MARK: - Helpers

    private func workingState() -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: 101, phase: .working,
            supportsAsyncTasks: true, supportsBackgroundSubagents: true, agentName: "claude-agent-acp",
            agentVersion: "0.110.0", mode: "auto", model: "claude-opus-4-6",
            sessionId: "fixture-session", usage: nil
        )
    }

    private final class Sends {
        var all: [(text: String, paths: [String])] = []
    }

    private func makeLiveModel() -> (CoordinatorChatModel, Sends) {
        let model = CoordinatorChatModel()
        let sends = Sends()
        model.sendMessage = { text, _, attachments, _ in
            sends.all.append((text, attachments.map(\.path)))
            return "send-\(sends.all.count)"
        }
        model.loadFixture(items: [])
        model.loadSendFixture(draft: "", outgoing: [])
        return (model, sends)
    }

    private func stage(_ data: Data, named name: String) throws -> CoordinatorChatDraftAttachment {
        let url = CoordinatorChatImageStaging.stagingDirectory().appendingPathComponent(name)
        try data.write(to: url)
        return CoordinatorChatDraftAttachment(id: UUID().uuidString, fileURL: url, filename: name, isStaged: true)
    }

    /// A noisy JPEG, padded past the end-of-image marker to at least `padTo`.
    private func noisePhoto(width: Int = 4032, height: Int = 3024, padTo: Int = 5_000_000) throws -> Data {
        var pixels = Data(count: width * height * 4)
        pixels.withUnsafeMutableBytes { arc4random_buf($0.baseAddress!, $0.count) }
        let image = try XCTUnwrap(CGImage(
            width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: width * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipLast.rawValue),
            provider: XCTUnwrap(CGDataProvider(data: pixels as CFData)),
            decode: nil, shouldInterpolate: false, intent: .defaultIntent
        ))
        var jpeg = try encode(image, as: .jpeg, quality: 0.3)
        if jpeg.count < padTo {
            jpeg.append(Data(count: padTo - jpeg.count))
        }
        return jpeg
    }

    private func encode(_ image: CGImage, as type: UTType, quality: Double) throws -> Data {
        let output = NSMutableData()
        let destination = try XCTUnwrap(CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(destination, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return output as Data
    }

    private func properties(of data: Data) throws -> [CFString: Any] {
        let source = try XCTUnwrap(CGImageSourceCreateWithData(data as CFData, nil))
        return try XCTUnwrap(CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any])
    }
}
