import Foundation
import XCTest
import DiffModel

final class ParserTests: XCTestCase {
    func testMetadataAndRecovery() {
        let patch = """
        diff --git a/old name b/new name
        similarity index 100%
        rename from old name
        rename to new name
        diff --git a/new b/new
        new file mode 100644
        --- /dev/null
        +++ b/new
        @@ -0,0 +1 @@
        +hello
        diff --git a/gone b/gone
        deleted file mode 100644
        --- a/gone
        +++ /dev/null
        @@ -1 +0,0 @@
        -bye
        diff --git a/script b/script
        old mode 100644
        new mode 100755
        diff --git a/image b/image
        Binary files a/image and b/image differ
        diff --git a/bad b/bad
        @@ -1,2 +1 @@
        -missing
        +replacement
        diff --git a/good b/good
        @@ -1 +1 @@
         intact
        """
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertEqual(document.files.count, 7)
        XCTAssertEqual(document.files[0].id, DiffFileID(oldPath: "old name", newPath: "new name"))
        XCTAssertEqual(document.files[0].status, .renamed)
        XCTAssertNil(document.files[1].id.oldPath)
        XCTAssertEqual(document.files[1].status, .added)
        XCTAssertNil(document.files[2].id.newPath)
        XCTAssertEqual(document.files[2].status, .deleted)
        XCTAssertEqual(document.files[3].newMode, "100755")
        XCTAssertTrue(document.files[4].isBinary)
        XCTAssertNotNil(document.files[5].error)
        XCTAssertTrue(document.files[5].hunks.isEmpty)
        XCTAssertTrue(document.text(in: document.files[5].rawByteRange)!.contains("+replacement"))
        XCTAssertNil(document.files[6].error)
        XCTAssertEqual(document.files[6].hunks[0].lines[0].oldLineNumber, 1)
    }

    func testQuotedPathsCRLFAndMissingNewline() {
        let patch = "diff --git \"a/caf\\303\\251\\tname\" \"b/caf\\303\\251\\tname\"\r\n"
            + "@@ -2 +3 @@\r\n-old\r\n\\ No newline at end of file\r\n+新\r\n\\ No newline at end of file"
        let document = DiffDocument(patch: Data(patch.utf8))
        let file = document.files[0]
        XCTAssertNil(file.error)
        XCTAssertEqual(file.id.newPath, "café\tname")
        let lines = file.hunks[0].lines
        XCTAssertEqual(document.text(in: lines[1].byteRange), "新")
        XCTAssertTrue(lines.allSatisfy(\.hasNoFinalNewline))
        XCTAssertNil(lines[0].address(in: file.id, side: .new))
        XCTAssertEqual(lines[1].address(in: file.id, side: .new)?.lineNumber, 3)
    }

    func testQuotedNonLatinPathsDecode() {
        for (quoted, decoded) in [("\\320\\224", "Д"), ("\\344\\270\\255", "中"), ("\\360\\237\\230\\200", "😀")] {
            let patch = "diff --git \"a/\(quoted)\" \"b/\(quoted)\"\n@@ -1 +1 @@\n x\n"
            let file = DiffDocument(patch: Data(patch.utf8)).files[0]
            XCTAssertNil(file.error, quoted)
            XCTAssertEqual(file.id.newPath, decoded)
        }
        let invalid = DiffDocument(patch: Data("diff --git \"a/\\377\" \"b/\\377\"\n".utf8))
        XCTAssertNotNil(invalid.files[0].error)
    }

    func testCarriageReturnInLFTransportIsContent() {
        let patch = "--- f\n+++ f\n@@ -1 +1 @@\n-old\r\n+old\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertNil(document.files[0].error)
        let lines = document.files[0].hunks[0].lines
        XCTAssertEqual(document.text(in: lines[0].byteRange), "old\r")
        XCTAssertEqual(document.text(in: lines[1].byteRange), "old")
    }

    func testPerFileAndWholePatchHaveSameAddresses() {
        let hunk = "@@ -5,2 +7,2 @@ function\n same\n-old\n+new"
        let whole = DiffDocument(patch: Data(("diff --git a/f b/f\n" + hunk).utf8))
        let parts = DiffDocument(files: [.init(oldPath: "f", newPath: "f", status: .modified, source: .patch(hunk))])
        XCTAssertEqual(whole.files[0].hunks[0].id, parts.files[0].hunks[0].id)
        let context = parts.files[0].hunks[0].lines[0]
        XCTAssertEqual(context.address(in: parts.files[0].id, side: .old)?.lineNumber, 5)
        XCTAssertEqual(context.address(in: parts.files[0].id, side: .new)?.lineNumber, 7)
        XCTAssertEqual(parts.bytes, Array(hunk.utf8))
    }

    func testInvalidInputIsNeverSilentlyShortened() {
        for patch in ["@@ -1 +1 @@\n-a", "@@ -1,2 +1,2 @@\n first\n\\ No newline at end of file\n second", "@@ -1 +1 @@\n-a\n+b\n+extra",
                      "@@ -9999999999999999999999999 +1 @@\n x", "@@ -1 +1 @@\n\\ No newline at end of file",
                      "@@ -1 +1 @@\n x\n@@ -1 +1 @@\n x", "not a patch"] {
            let document = DiffDocument(files: [.init(oldPath: "f", newPath: "f", status: .modified, source: .patch(patch))])
            XCTAssertNotNil(document.files[0].error, patch)
            XCTAssertTrue(document.files[0].hunks.isEmpty)
            XCTAssertEqual(document.text(in: document.files[0].rawByteRange), patch)
        }
        let invalid = DiffDocument(patch: Data([0xFF, 10]))
        XCTAssertNotNil(invalid.files[0].error)
        XCTAssertEqual(invalid.bytes, [0xFF, 10])
    }

    func testGeneratedLargePatch() {
        let count = 200_000
        var patch = "diff --git a/large b/large\n@@ -0,0 +1,\(count) @@\n"
        for index in 1...count { patch += "+line \(index)\n" }
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertNil(document.files[0].error)
        let lines = document.files[0].hunks[0].lines
        XCTAssertEqual(lines.count, count)
        XCTAssertEqual(lines.last?.newLineNumber, count)
        XCTAssertEqual(document.text(in: lines.last!.byteRange), "line 200000")
        XCTAssertEqual(document.bytes.count, patch.utf8.count)
    }
}
