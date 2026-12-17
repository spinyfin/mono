import Foundation
import XCTest
import DiffModel

final class BoundaryTests: XCTestCase {
    func testPlainUnifiedFilesAndHeaderLikeContent() {
        let patch = "--- old\tdate\n+++ new\tdate\n@@ -1 +1 @@\n--- content\n+++ content\n--- next\n+++ next\n@@ -1 +1 @@\n x\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertEqual(document.files.count, 2)
        XCTAssertTrue(document.files.allSatisfy { $0.error == nil })
        XCTAssertEqual(document.text(in: document.files[0].hunks[0].lines[0].byteRange), "-- content")
        XCTAssertEqual(document.files[1].id.newPath, "next")
    }

    func testPerFileBufferOffsetsAndUnavailableInput() {
        let first = "@@ -0,0 +1 @@\n+one"
        let second = "@@ -1 +1 @@\n-old\n+two\n"
        let document = DiffDocument(files: [
            .init(oldPath: nil, newPath: "first", status: .added, source: .patch(first)),
            .init(oldPath: "second", newPath: "second", status: .modified, source: .patch(second)),
            .init(oldPath: nil, newPath: "third", status: .added, source: .unavailable(message: "Too large", canCompute: true)),
        ])
        XCTAssertEqual(document.text(in: document.files[1].rawByteRange), second)
        XCTAssertEqual(document.text(in: document.files[1].hunks[0].lines[1].byteRange), "two")
        XCTAssertNil(document.files[2].error)
        XCTAssertEqual(document.files[2].unavailable?.message, "Too large")
        XCTAssertEqual(document.files[2].unavailable?.canCompute, true)
        XCTAssertNil(document.files[0].unavailable)
        XCTAssertEqual(document.bytes, Array((first + second).utf8))
    }

    func testInvalidHunkDoesNotSwallowTheNextPlainFile() {
        let next = "--- good\n+++ good\n@@ -1 +1 @@\n y\n"
        let broken = [
            "@@ -1,2 +1,2 @@\n x\ninvalid\n", // invalid line prefix
            "@@ -1,3 +1,3 @@\n x\n",          // truncated on both sides
            "@@ -1,2 +1 @@\n x\n",            // truncated on the old side only
            "@@ bad @@\n x\n",               // unparseable hunk header
        ]
        for hunk in broken {
            let document = DiffDocument(patch: Data(("--- bad\n+++ bad\n" + hunk + next).utf8))
            XCTAssertEqual(document.files.count, 2, hunk)
            XCTAssertNotNil(document.files.first?.error, hunk)
            XCTAssertNil(document.files.last?.error, hunk)
            XCTAssertEqual(document.files.last?.id.newPath, "good", hunk)
            XCTAssertEqual(document.files.last?.hunks.first?.lines.count, 1, hunk)
        }
    }

    func testHeaderLikeLastChangeBeforeAnotherHunkIsContent() {
        let patch = "--- f\n+++ f\n@@ -1 +1 @@\n--- a\n+++ b\n@@ -5 +5 @@\n x\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertEqual(document.files.count, 1)
        XCTAssertNil(document.files[0].error)
        XCTAssertEqual(document.files[0].hunks.count, 2)
    }

    func testGitBinaryPayloadAndCopy() {
        let document = DiffDocument(patch: Data("diff --git a/a b/b\nsimilarity index 100%\ncopy from a\ncopy to b\nGIT binary patch\nliteral 2\nencoded payload\n".utf8))
        XCTAssertNil(document.files[0].error)
        XCTAssertTrue(document.files[0].isBinary)
        XCTAssertEqual(document.files[0].status, .copied)
        XCTAssertTrue(document.files[0].hunks.isEmpty)
    }

    func testMalformedQuotedPathAndPreambleRetainBytes() {
        let patch = "preamble\ndiff --git \"a/bad\\q\" b/good\n@@ -1 +1 @@\n x\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertEqual(document.files.count, 2)
        XCTAssertTrue(document.files.allSatisfy { $0.error != nil })
        XCTAssertEqual(document.files.map { document.text(in: $0.rawByteRange)! }.joined(), patch)
    }
}
