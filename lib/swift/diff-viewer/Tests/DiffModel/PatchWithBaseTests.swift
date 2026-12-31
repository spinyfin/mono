import Foundation
import XCTest
import DiffModel

final class PatchWithBaseTests: XCTestCase {
    func testExcerptRetainsFullSourceWhenOmittedEditsShiftLineNumbers() throws {
        let patch = "@@ -1,3 +1,4 @@\n-let value = 1\n+let value = 2\n+// inserted above the excerpt\n let other = 3\n print(other)\n"
        let base = "let value = 1\nlet other = 3\nprint(other)\n"
        let source = DiffDocument(files: [DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
            source: .patchWithBase(patch, base: Data(base.utf8)))])
        let excerpt = "diff --git a/a.swift b/a.swift\n--- a/a.swift\n+++ b/a.swift\n@@ -2,2 +3,2 @@\n let other = 3\n print(other)\n"
        let projected = try XCTUnwrap(source.excerpt(patch: Data(excerpt.utf8)))
        let file = try XCTUnwrap(projected.files.first)
        XCTAssertEqual(projected.fullText(for: file, side: .old), base)
        XCTAssertEqual(projected.fullText(for: file, side: .new),
                       "let value = 2\n// inserted above the excerpt\nlet other = 3\nprint(other)\n")
        XCTAssertEqual(file.hunks.flatMap(\.lines).compactMap(\.oldLineNumber), [2, 3])
        XCTAssertEqual(file.hunks.flatMap(\.lines).compactMap(\.newLineNumber), [3, 4])
        XCTAssertTrue(file.hasCompleteContents)
        XCTAssertTrue(file.isExcerpt)
        XCTAssertFalse(file.canRevealHiddenContext, "Omitted edits must not become unchanged context")
        XCTAssertFalse(source.files[0].isExcerpt)
        XCTAssertTrue(source.files[0].canRevealHiddenContext)
        XCTAssertNil(source.excerpt(patch: Data(excerpt.replacingOccurrences(of: "other = 3", with: "other = 9").utf8)))
        XCTAssertNil(source.excerpt(patch: Data(excerpt.replacingOccurrences(of: "+3,2", with: "+4,2").utf8)))
        let inventedAddition = excerpt.replacingOccurrences(of: "-2,2", with: "-3,1")
            .replacingOccurrences(of: "\n let other = 3", with: "\n+let other = 3")
        XCTAssertNil(source.excerpt(patch: Data(inventedAddition.utf8)), "An unchanged line cannot become an addition")
        let partial = DiffDocument(files: [DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
            source: .patch(patch))])
        XCTAssertNil(partial.excerpt(patch: Data(excerpt.utf8)), "Unverified source cannot back an excerpt")
    }

    func testExcerptPreservesAbsentSidesAndMissingFinalNewline() throws {
        let contents = Data("first\nlast".utf8)
        let source = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: "added.txt", status: .added, source: .contents(old: nil, new: contents)),
            DiffFileInput(oldPath: "deleted.txt", newPath: nil, status: .deleted, source: .contents(old: contents, new: nil)),
        ])
        let patch = "diff --git a/added.txt b/added.txt\n--- /dev/null\n+++ b/added.txt\n@@ -0,0 +2,1 @@\n+last\n\\ No newline at end of file\n"
            + "diff --git a/deleted.txt b/deleted.txt\n--- a/deleted.txt\n+++ /dev/null\n@@ -2,1 +0,0 @@\n-last\n\\ No newline at end of file\n"
        let projected = try XCTUnwrap(source.excerpt(patch: Data(patch.utf8)))
        let added = try XCTUnwrap(projected.files.first { $0.status == .added })
        let deleted = try XCTUnwrap(projected.files.first { $0.status == .deleted })
        XCTAssertNil(projected.fullContent(for: added, side: .old))
        XCTAssertEqual(projected.fullContent(for: added, side: .new), contents)
        XCTAssertEqual(projected.fullContent(for: deleted, side: .old), contents)
        XCTAssertNil(projected.fullContent(for: deleted, side: .new))
        XCTAssertTrue(added.hunks.flatMap(\.lines).allSatisfy(\.hasNoFinalNewline))
        XCTAssertTrue(deleted.hunks.flatMap(\.lines).allSatisfy(\.hasNoFinalNewline))
        XCTAssertNil(source.excerpt(patch: Data(patch.replacingOccurrences(of: "\\ No newline at end of file\n", with: "").utf8)))
    }

    func testPatchWithBaseDerivesNewFileAcrossMultipleHunks() {
        let base = (1...20).map { "line \($0)\n" }.joined()
        let patch = """
        @@ -2,3 +2,4 @@
         line 2
        -line 3
        +line 3a
        +line 3b
         line 4
        @@ -15,3 +16,2 @@
         line 15
        -line 16
         line 17
        """ + "\n"
        var expectedLines = (1...20).map { "line \($0)\n" }
        expectedLines.replaceSubrange(2...2, with: ["line 3a\n", "line 3b\n"])
        expectedLines.remove(at: 16)
        let expectedNew = expectedLines.joined()

        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: "a.swift", newPath: "b.swift", status: .renamed,
                          source: .patchWithBase(patch, base: Data(base.utf8)))
        ])
        let file = doc.files[0]
        XCTAssertNil(file.error)
        XCTAssertNil(file.baseRejection)
        XCTAssertFalse(file.isComputed)
        XCTAssertTrue(file.hasCompleteContents)
        XCTAssertTrue(file.hasFullContent(for: .old))
        XCTAssertTrue(file.hasFullContent(for: .new))
        XCTAssertEqual(doc.fullText(for: file, side: .old), base)
        XCTAssertEqual(doc.fullText(for: file, side: .new), expectedNew)
        XCTAssertEqual(file.hunks.count, 2)
    }

    func testPatchWithBaseZeroContextAndZeroHunks() {
        let base = "a\nb\nc\nd\n"
        // Zero-context prepend, middle insert, and deletion separated by unchanged lines.
        let u0Patch = """
        @@ -0,0 +1 @@
        +head
        @@ -2,0 +4 @@
        +mid
        @@ -4 +5,0 @@
        -d
        """ + "\n"
        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: "f", newPath: "f", status: .modified,
                          source: .patchWithBase(u0Patch, base: Data(base.utf8))),
            // Zero-hunk rename with base keeps identical old and new contents.
            DiffFileInput(oldPath: "old", newPath: "new", status: .renamed,
                          source: .patchWithBase("", base: Data(base.utf8))),
            // Emptying a modified file.
            DiffFileInput(oldPath: "clear", newPath: "clear", status: .modified,
                          source: .patchWithBase("@@ -1,4 +0,0 @@\n-a\n-b\n-c\n-d\n", base: Data(base.utf8))),
            // Populating an empty modified file.
            DiffFileInput(oldPath: "fill", newPath: "fill", status: .modified,
                          source: .patchWithBase("@@ -0,0 +1,2 @@\n+x\n+y\n", base: Data())),
        ])
        XCTAssertNil(doc.files[0].error)
        XCTAssertNil(doc.files[0].baseRejection)
        XCTAssertEqual(doc.fullText(for: doc.files[0], side: .new), "head\na\nb\nmid\nc\n")
        XCTAssertEqual(doc.fullText(for: doc.files[1], side: .old), base)
        XCTAssertEqual(doc.fullText(for: doc.files[1], side: .new), base)
        XCTAssertEqual(doc.fullText(for: doc.files[2], side: .new), "")
        XCTAssertEqual(doc.fullText(for: doc.files[3], side: .old), "")
        XCTAssertEqual(doc.fullText(for: doc.files[3], side: .new), "x\ny\n")
    }

    func testPatchWithBaseCRLFAndMissingFinalNewline() {
        // 1. CRLF base + LF-transport patch (git diff style).
        let crlfBase = "one\r\ntwo\r\nthree\r\n"
        let lfTransportPatch = "@@ -1,3 +1,3 @@\n one\r\n-two\r\n+TWO\r\n three\r\n"
        // 2. CRLF base + CRLF-transport patch.
        let crlfTransportPatch = "@@ -1,3 +1,3 @@\r\n one\r\n-two\r\n+TWO\r\n three\r\n"
        // 3. LF base + CRLF-transport patch.
        let lfBase = "one\ntwo\nthree\n"
        // 4. CRLF -> LF conversion in LF-transport patch.
        let crlfToLF = "@@ -1,3 +1,3 @@\n-one\r\n-two\r\n-three\r\n+one\n+two\n+three\n"
        // 5. Missing final newline removed, added, and preserved.
        let noNLBase = "a\nb"
        let addNLPatch = "@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+b\n"
        let keepNLPatch = "@@ -1,2 +1,2 @@\n-a\n+A\n b\n\\ No newline at end of file\n"
        let removeNLPatch = "@@ -1,2 +1,2 @@\n a\n-b\n+b\n\\ No newline at end of file\n"

        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: "1", newPath: "1", status: .modified,
                          source: .patchWithBase(lfTransportPatch, base: Data(crlfBase.utf8))),
            DiffFileInput(oldPath: "2", newPath: "2", status: .modified,
                          source: .patchWithBase(crlfTransportPatch, base: Data(crlfBase.utf8))),
            DiffFileInput(oldPath: "3", newPath: "3", status: .modified,
                          source: .patchWithBase(crlfTransportPatch, base: Data(lfBase.utf8))),
            DiffFileInput(oldPath: "4", newPath: "4", status: .modified,
                          source: .patchWithBase(crlfToLF, base: Data(crlfBase.utf8))),
            DiffFileInput(oldPath: "5", newPath: "5", status: .modified,
                          source: .patchWithBase(addNLPatch, base: Data(noNLBase.utf8))),
            DiffFileInput(oldPath: "6", newPath: "6", status: .modified,
                          source: .patchWithBase(keepNLPatch, base: Data(noNLBase.utf8))),
            DiffFileInput(oldPath: "7", newPath: "7", status: .modified,
                          source: .patchWithBase(removeNLPatch, base: Data("a\nb\n".utf8))),
        ])

        for file in doc.files {
            XCTAssertNil(file.error, file.id.newPath ?? "")
            XCTAssertNil(file.baseRejection, file.id.newPath ?? "")
            XCTAssertTrue(file.hasCompleteContents, file.id.newPath ?? "")
        }
        XCTAssertEqual(doc.fullText(for: doc.files[0], side: .new), "one\r\nTWO\r\nthree\r\n")
        XCTAssertEqual(doc.fullText(for: doc.files[1], side: .new), "one\r\nTWO\r\nthree\r\n")
        XCTAssertEqual(doc.fullText(for: doc.files[2], side: .new), "one\nTWO\nthree\n")
        XCTAssertEqual(doc.fullText(for: doc.files[3], side: .new), "one\ntwo\nthree\n")
        XCTAssertEqual(doc.fullText(for: doc.files[4], side: .new), "a\nb\n")
        XCTAssertEqual(doc.fullText(for: doc.files[5], side: .new), "A\nb")
        XCTAssertEqual(doc.fullText(for: doc.files[6], side: .new), "a\nb")
    }

    func testMismatchedBaseIsRejectedAndPatchRemainsUsable() {
        let cases: [(name: String, status: DiffFileStatus, oldPath: String?, newPath: String?, patch: String, base: Data)] = [
            ("wrong context line", .modified, "f", "f",
             "@@ -1,2 +1,2 @@\n same\n-old\n+new\n", Data("WRONG\nold\n".utf8)),
            ("wrong deleted line", .modified, "f", "f",
             "@@ -1,2 +1,2 @@\n same\n-old\n+new\n", Data("same\nWRONG\n".utf8)),
            ("base too short", .modified, "f", "f",
             "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n", Data("a\nb\n".utf8)),
            ("LF base against CRLF patch content", .modified, "f", "f",
             "@@ -1 +1 @@\n-old\r\n+new\n", Data("old\n".utf8)),
            ("missing newline claimed when base has newline", .modified, "f", "f",
             "@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n", Data("a\n".utf8)),
            ("base lacks newline when patch expects newline", .modified, "f", "f",
             "@@ -1 +1 @@\n-a\n+b\n", Data("a".utf8)),
            ("extra base lines after no-final-newline addition", .modified, "f", "f",
             "@@ -1 +1 @@\n-a\n+b\n\\ No newline at end of file\n", Data("a\nextra\n".utf8)),
            ("non-UTF-8 base", .modified, "f", "f",
             "@@ -1 +1 @@\n-a\n+b\n", Data([0xFF, 0xFE])),
            ("NUL byte in base", .modified, "f", "f",
             "@@ -1 +1 @@\n-a\n+b\n", Data([0x61, 0x00, 0x0A])),
            ("non-empty base for added file", .added, nil, "f",
             "@@ -0,0 +1 @@\n+hello\n", Data("unexpected\n".utf8)),
            ("deleted file base has undeleted lines", .deleted, "f", nil,
             "@@ -1 +0,0 @@\n-gone\n", Data("gone\nextra\n".utf8)),
            ("hunk newStart disagrees with running offset", .modified, "f", "f",
             "@@ -1 +1,2 @@\n-a\n+a1\n+a2\n@@ -3 +3 @@\n-c\n+C\n", Data("a\nb\nc\n".utf8)),
        ]

        for testCase in cases {
            let doc = DiffDocument(files: [
                DiffFileInput(oldPath: testCase.oldPath, newPath: testCase.newPath, status: testCase.status,
                              source: .patchWithBase(testCase.patch, base: testCase.base))
            ])
            let file = doc.files[0]
            XCTAssertNil(file.error, testCase.name)
            XCTAssertNotNil(file.baseRejection, testCase.name)
            XCTAssertFalse(file.hunks.isEmpty, testCase.name)
            XCTAssertFalse(file.hasCompleteContents, testCase.name)
            XCTAssertFalse(file.hasFullContent(for: .old), testCase.name)
            XCTAssertFalse(file.hasFullContent(for: .new), testCase.name)
            XCTAssertNil(doc.fullContent(for: file, side: .old), testCase.name)
            XCTAssertNil(doc.fullContent(for: file, side: .new), testCase.name)
        }
    }

    func testMalformedPatchWithBaseReportsParseError() {
        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: "f", newPath: "f", status: .modified,
                          source: .patchWithBase("@@ -1,3 +1,3 @@\n-only-one\n", base: Data("only-one\n".utf8)))
        ])
        let file = doc.files[0]
        XCTAssertNotNil(file.error)
        XCTAssertNil(file.baseRejection)
        XCTAssertTrue(file.hunks.isEmpty)
        XCTAssertFalse(file.hasCompleteContents)
    }

    func testAddedAndDeletedFilesNeedNoBase() {
        let perFile = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: "added.swift", status: .added,
                          source: .patch("@@ -0,0 +1,2 @@\n+let a = 1\n+let b = 2\n")),
            DiffFileInput(oldPath: nil, newPath: "added-no-nl.txt", status: .added,
                          source: .patch("@@ -0,0 +1 @@\n+tail\n\\ No newline at end of file")),
            DiffFileInput(oldPath: nil, newPath: "added-empty.txt", status: .added,
                          source: .patch("")),
            DiffFileInput(oldPath: "deleted.swift", newPath: nil, status: .deleted,
                          source: .patch("@@ -1,2 +0,0 @@\n-old 1\n-old 2\n")),
            DiffFileInput(oldPath: "deleted-empty.txt", newPath: nil, status: .deleted,
                          source: .patch("")),
            // Incomplete added/deleted patches (not starting at line 1) must not claim complete content.
            DiffFileInput(oldPath: nil, newPath: "partial-add.txt", status: .added,
                          source: .patch("@@ -0,0 +5,1 @@\n+later\n")),
            DiffFileInput(oldPath: "partial-del.txt", newPath: nil, status: .deleted,
                          source: .patch("@@ -5,1 +0,0 @@\n-later\n")),
            // Matching base also works for added (empty) and deleted (matching).
            DiffFileInput(oldPath: nil, newPath: "added-with-empty-base.txt", status: .added,
                          source: .patchWithBase("@@ -0,0 +1 @@\n+hi\n", base: Data())),
            DiffFileInput(oldPath: "deleted-with-base.txt", newPath: nil, status: .deleted,
                          source: .patchWithBase("@@ -1 +0,0 @@\n-bye\n", base: Data("bye\n".utf8))),
        ])

        XCTAssertTrue(perFile.files[0].hasCompleteContents)
        XCTAssertNil(perFile.fullContent(for: perFile.files[0], side: .old))
        XCTAssertEqual(perFile.fullText(for: perFile.files[0], side: .new), "let a = 1\nlet b = 2\n")

        XCTAssertTrue(perFile.files[1].hasCompleteContents)
        XCTAssertEqual(perFile.fullText(for: perFile.files[1], side: .new), "tail")

        XCTAssertTrue(perFile.files[2].hasCompleteContents)
        XCTAssertEqual(perFile.fullText(for: perFile.files[2], side: .new), "")

        XCTAssertTrue(perFile.files[3].hasCompleteContents)
        XCTAssertEqual(perFile.fullText(for: perFile.files[3], side: .old), "old 1\nold 2\n")
        XCTAssertNil(perFile.fullContent(for: perFile.files[3], side: .new))

        XCTAssertTrue(perFile.files[4].hasCompleteContents)
        XCTAssertEqual(perFile.fullText(for: perFile.files[4], side: .old), "")

        XCTAssertFalse(perFile.files[5].hasCompleteContents)
        XCTAssertNil(perFile.fullContent(for: perFile.files[5], side: .new))

        XCTAssertFalse(perFile.files[6].hasCompleteContents)
        XCTAssertNil(perFile.fullContent(for: perFile.files[6], side: .old))

        XCTAssertTrue(perFile.files[7].hasCompleteContents)
        XCTAssertNil(perFile.fullContent(for: perFile.files[7], side: .old))
        XCTAssertEqual(perFile.fullText(for: perFile.files[7], side: .new), "hi\n")

        XCTAssertTrue(perFile.files[8].hasCompleteContents)
        XCTAssertEqual(perFile.fullText(for: perFile.files[8], side: .old), "bye\n")
        XCTAssertNil(perFile.fullContent(for: perFile.files[8], side: .new))

        // Whole-patch documents also derive added/deleted sides without copying into document.bytes.
        let wholePatch = """
        diff --git a/new.txt b/new.txt
        new file mode 100644
        --- /dev/null
        +++ b/new.txt
        @@ -0,0 +1,2 @@
        +hello
        +world
        diff --git a/gone.txt b/gone.txt
        deleted file mode 100644
        --- a/gone.txt
        +++ /dev/null
        @@ -1 +0,0 @@
        -farewell
        diff --git a/mod.txt b/mod.txt
        @@ -1 +1 @@
        -a
        +b
        diff --git a/img.png b/img.png
        new file mode 100644
        Binary files /dev/null and b/img.png differ
        """ + "\n"
        let whole = DiffDocument(patch: Data(wholePatch.utf8))
        XCTAssertEqual(whole.bytes, Array(wholePatch.utf8))
        XCTAssertTrue(whole.files[0].hasCompleteContents)
        XCTAssertEqual(whole.fullText(for: whole.files[0], side: .new), "hello\nworld\n")
        XCTAssertTrue(whole.files[1].hasCompleteContents)
        XCTAssertEqual(whole.fullText(for: whole.files[1], side: .old), "farewell\n")
        XCTAssertFalse(whole.files[2].hasCompleteContents)
        XCTAssertNil(whole.fullContent(for: whole.files[2], side: .old))
        XCTAssertFalse(whole.files[3].hasCompleteContents)
    }

    func testMixedSourcesInSingleDocumentAndApplyPatchAPI() {
        let doc = DiffDocument(files: [
            DiffFileInput(oldPath: "patch-only", newPath: "patch-only", status: .modified,
                          source: .patch("@@ -1 +1 @@\n-old\n+new\n")),
            DiffFileInput(oldPath: nil, newPath: "added-patch", status: .added,
                          source: .patch("@@ -0,0 +1 @@\n+fresh\n")),
            DiffFileInput(oldPath: "with-base", newPath: "with-base", status: .modified,
                          source: .patchWithBase("@@ -2 +2 @@\n-b\n+B\n", base: Data("a\nb\nc\n".utf8))),
            DiffFileInput(oldPath: "bad-base", newPath: "bad-base", status: .modified,
                          source: .patchWithBase("@@ -1 +1 @@\n-x\n+y\n", base: Data("wrong\n".utf8))),
            DiffFileInput(oldPath: "computed", newPath: "computed", status: .modified,
                          source: .contents(old: Data("1\n2\n3\n".utf8), new: Data("1\nTWO\n3\n".utf8))),
            DiffFileInput(oldPath: "binary", newPath: "binary", status: .modified,
                          source: .contents(old: Data([0xFF]), new: Data("ok\n".utf8))),
            DiffFileInput(oldPath: "large", newPath: "large", status: .modified,
                          source: .unavailable(message: "Too large", canCompute: true)),
        ])

        XCTAssertEqual(doc.files.count, 7)
        XCTAssertEqual(doc.text(in: doc.files[0].hunks[0].lines[1].byteRange), "new")
        XCTAssertEqual(doc.fullText(for: doc.files[1], side: .new), "fresh\n")
        XCTAssertEqual(doc.fullText(for: doc.files[2], side: .old), "a\nb\nc\n")
        XCTAssertEqual(doc.fullText(for: doc.files[2], side: .new), "a\nB\nc\n")
        XCTAssertNotNil(doc.files[3].baseRejection)
        XCTAssertEqual(doc.text(in: doc.files[3].hunks[0].lines[1].byteRange), "y")
        XCTAssertTrue(doc.files[4].isComputed)
        XCTAssertEqual(doc.text(in: doc.files[4].hunks[0].lines[2].byteRange), "TWO")
        XCTAssertEqual(doc.fullText(for: doc.files[4], side: .new), "1\nTWO\n3\n")
        XCTAssertTrue(doc.files[5].isBinary)
        XCTAssertEqual(doc.files[5].unavailable?.canCompute, false)
        XCTAssertEqual(doc.files[6].unavailable?.message, "Too large")
        XCTAssertEqual(doc.files[6].unavailable?.canCompute, true)

        // Patch-only file can later verify and derive against an asynchronously fetched base.
        XCTAssertEqual(doc.applyPatch(of: doc.files[0], toBase: Data("old\n".utf8)),
                       .applied(newContent: Data("new\n".utf8)))
        if case .rejected = doc.applyPatch(of: doc.files[0], toBase: Data("stale\n".utf8)) {
            // expected
        } else {
            XCTFail("Expected stale base to be rejected")
        }
    }
}
