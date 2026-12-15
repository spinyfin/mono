import Foundation
import XCTest
@testable import UpdateCore

final class ChecksumSidecarTests: XCTestCase {
    func testAcceptsUppercaseDigestAndReleaseLineEndings() throws {
        let digest = String(repeating: "AB", count: 32)
        for ending in ["", "\n", "\r\n", "\n\n", "\r\n\r\n"] {
            let parsed = try ChecksumSidecar.parse(
                Data("\(digest)  Boss.zip\(ending)".utf8), expectedAssetName: "Boss.zip")
            XCTAssertEqual(parsed, digest.lowercased())
        }
    }

    func testRejectsInvalidDigestAndExtraEntries() {
        for contents in [
            "", "abc  Boss.zip\n",
            "\(String(repeating: "g", count: 64))  Boss.zip\n",
            "\(String(repeating: "a", count: 64))  Boss.zip\nextra\n",
        ] {
            XCTAssertThrowsError(try ChecksumSidecar.parse(
                Data(contents.utf8), expectedAssetName: "Boss.zip"))
        }
        XCTAssertThrowsError(try ChecksumSidecar.parse(Data([0xff]), expectedAssetName: "Boss.zip"))
    }
}
