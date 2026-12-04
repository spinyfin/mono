import AppKit
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Boss

final class CoordinatorChatHEIFTests: XCTestCase {
    func testHEICPasteConvertsOrientationAndStripsGPS() throws {
        let fixture = try heicFixture()
        let original = try XCTUnwrap(CGImageSourceCreateWithData(fixture as CFData, nil))
        let originalProperties = try XCTUnwrap(CGImageSourceCopyPropertiesAtIndex(original, 0, nil) as? [CFString: Any])
        XCTAssertNotNil(originalProperties[kCGImagePropertyGPSDictionary])
        XCTAssertEqual(originalProperties[kCGImagePropertyOrientation] as? Int, 6)
        for ext in ["heic", "heif"] {
            let url = CoordinatorChatImageStaging.writableRoot().appendingPathComponent("\(UUID().uuidString).\(ext)")
            try fixture.write(to: url)
            defer { try? FileManager.default.removeItem(at: url) }
            let board = NSPasteboard.withUniqueName()
            XCTAssertTrue(board.writeObjects([url as NSURL]))
            XCTAssertTrue(CoordinatorChatImageStaging.containsOnlyImageFiles(board))
            let attachments = CoordinatorChatImageStaging.ingest(from: board, remaining: 8)
            defer { CoordinatorChatImageStaging.removeIfStaged(attachments) }
            let staged = try XCTUnwrap(attachments.first)
            XCTAssertNil(staged.rejection)
            XCTAssertEqual(staged.fileURL.pathExtension, "jpg")
            let output = try XCTUnwrap(CGImageSourceCreateWithURL(staged.fileURL as CFURL, nil))
            XCTAssertEqual(CGImageSourceGetType(output) as String?, UTType.jpeg.identifier)
            let properties = try XCTUnwrap(CGImageSourceCopyPropertiesAtIndex(output, 0, nil) as? [CFString: Any])
            XCTAssertEqual(properties[kCGImagePropertyPixelWidth] as? Int, 40)
            XCTAssertEqual(properties[kCGImagePropertyPixelHeight] as? Int, 80)
            XCTAssertNil(properties[kCGImagePropertyGPSDictionary])
            XCTAssertTrue(properties[kCGImagePropertyOrientation] == nil || properties[kCGImagePropertyOrientation] as? Int == 1)
        }
    }

    @MainActor
    func testRawHEICPasteAndDropConvertAndCorruptDataShowsError() async throws {
        let fixture = try heicFixture()
        let board = NSPasteboard.withUniqueName()
        XCTAssertTrue(board.setData(fixture, forType: NSPasteboard.PasteboardType(UTType.heic.identifier)))
        let pasted = CoordinatorChatImageStaging.ingest(from: board, remaining: 8)
        let provider = NSItemProvider()
        provider.registerDataRepresentation(forTypeIdentifier: UTType.heic.identifier, visibility: .all) { completion in
            completion(fixture, nil)
            return nil
        }
        let dropped = await CoordinatorChatImageStaging.ingest(providers: [provider], remaining: 8)
        defer { CoordinatorChatImageStaging.removeIfStaged(pasted + dropped) }
        XCTAssertEqual(pasted.first?.fileURL.pathExtension, "jpg")
        XCTAssertEqual(dropped.first?.fileURL.pathExtension, "jpg")
        let url = CoordinatorChatImageStaging.writableRoot().appendingPathComponent("\(UUID().uuidString).heic")
        try Data("corrupt HEIC".utf8).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }
        let failed = try XCTUnwrap(CoordinatorChatImageStaging.stageCopy(of: url))
        defer { CoordinatorChatImageStaging.removeIfStaged([failed]) }
        XCTAssertEqual(failed.rejection, .conversionFailed)
        XCTAssertTrue(failed.rejection!.chipMessage.contains("convert"))
        XCTAssertNotEqual(failed.fileURL, url)
        let model = CoordinatorChatModel()
        model.loadFixture(items: [])
        model.loadSendFixture(draft: "", outgoing: [])
        XCTAssertTrue(model.canSend)
        model.draft = "photo"
        model.draftAttachments = [failed]
        XCTAssertFalse(model.canSubmitDraft)
        XCTAssertFalse(model.submitDraft())
        XCTAssertFalse(model.send(text: "photo", attachments: [failed]))
    }

    func testHEICWithAlphaConvertsToPNG() throws {
        let fixture = try heicFixture(alpha: true)
        let attachment = CoordinatorChatImageStaging.stageHEIF(fixture, filename: "transparent.heic")
        defer { CoordinatorChatImageStaging.removeIfStaged([attachment]) }
        XCTAssertNil(attachment.rejection)
        XCTAssertEqual(attachment.filename, "transparent.png")
        let source = try XCTUnwrap(CGImageSourceCreateWithURL(attachment.fileURL as CFURL, nil))
        XCTAssertEqual(CGImageSourceGetType(source) as String?, UTType.png.identifier)
        let properties = try XCTUnwrap(CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any])
        XCTAssertEqual(properties[kCGImagePropertyHasAlpha] as? Bool, true)
        XCTAssertNil(properties[kCGImagePropertyGPSDictionary])
    }

    /// Build a real HEIC fixture with non-square pixels, EXIF rotation and GPS.
    private func heicFixture(alpha: Bool = false) throws -> Data {
        let context = try XCTUnwrap(CGContext(
            data: nil, width: 80, height: 40, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: (alpha ? CGImageAlphaInfo.premultipliedLast : .noneSkipLast).rawValue
        ))
        context.setFillColor(NSColor.red.withAlphaComponent(alpha ? 0.5 : 1).cgColor)
        context.fill(CGRect(x: 0, y: 0, width: 80, height: 40))
        let image = try XCTUnwrap(context.makeImage())
        let data = NSMutableData()
        let destination = try XCTUnwrap(CGImageDestinationCreateWithData(data, UTType.heic.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(destination, image, [
            kCGImagePropertyOrientation: 6,
            kCGImagePropertyGPSDictionary: [
                kCGImagePropertyGPSLatitude: 37.0, kCGImagePropertyGPSLatitudeRef: "N",
                kCGImagePropertyGPSLongitude: 122.0, kCGImagePropertyGPSLongitudeRef: "W",
            ],
        ] as CFDictionary)
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return data as Data
    }
}
