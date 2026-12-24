import BossChatImage
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers
import XCTest

final class ChatImageTests: XCTestCase {
    func testConversionAppliesOrientationAndDropsGPS() throws {
        let fixture = try image(as: .heic)
        XCTAssertNotNil(try properties(of: fixture)[kCGImagePropertyGPSDictionary])
        XCTAssertEqual(ChatImageHeader(data: fixture)?.isAcceptedFormat, false)

        let output = try XCTUnwrap(ChatImageConverter.convert(fixture))

        XCTAssertEqual(output.mimeType, "image/jpeg")
        let header = try XCTUnwrap(ChatImageHeader(data: output.data))
        XCTAssertEqual(header.type, .jpeg)
        XCTAssertEqual([header.width, header.height], [40, 80])
        XCTAssertNil(try properties(of: output.data)[kCGImagePropertyGPSDictionary])
    }

    func testAnImageWithAlphaStaysPNG() throws {
        let output = try XCTUnwrap(ChatImageConverter.convert(try image(as: .tiff, alpha: true)))

        XCTAssertEqual(output.extensionName, "png")
        XCTAssertEqual(ChatImageHeader(data: output.data)?.type, .png)
        XCTAssertNil(try properties(of: output.data)[kCGImagePropertyGPSDictionary])
    }

    func testBytesThatAreNotAnImageAreRefused() {
        XCTAssertNil(ChatImageHeader(data: Data("not an image".utf8)))
        XCTAssertNil(ChatImageConverter.convert(Data("not an image".utf8)))
    }

    private func properties(of data: Data) throws -> [CFString: Any] {
        let source = try XCTUnwrap(CGImageSourceCreateWithData(data as CFData, nil))
        return try XCTUnwrap(CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any])
    }

    /// 80×40, rotated a quarter turn by EXIF, with a GPS position.
    private func image(as type: UTType, alpha: Bool = false) throws -> Data {
        let context = try XCTUnwrap(CGContext(
            data: nil, width: 80, height: 40, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: (alpha ? CGImageAlphaInfo.premultipliedLast : .noneSkipLast).rawValue
        ))
        context.setFillColor(CGColor(red: 1, green: 0, blue: 0, alpha: alpha ? 0.5 : 1))
        context.fill(CGRect(x: 0, y: 0, width: 80, height: 40))
        let data = NSMutableData()
        let destination = try XCTUnwrap(CGImageDestinationCreateWithData(data, type.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(destination, try XCTUnwrap(context.makeImage()), [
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
