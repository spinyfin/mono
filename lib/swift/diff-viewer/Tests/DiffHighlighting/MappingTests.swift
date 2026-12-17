import DiffHighlighting
import DiffModel
import Foundation
import XCTest

@MainActor
final class MappingTests: XCTestCase {
    private func document(_ patch: String) -> DiffDocument {
        DiffDocument(files: [.init(oldPath: "before.rs", newPath: "after.rs", status: .renamed, source: .patch(patch))])
    }

    private func highlight(_ document: DiffDocument, old: String?, new: String?) async throws -> DiffSyntaxHighlights {
        try await FullFileHighlighter().highlights(document: document, file: document.files[0].id,
            oldContents: old.map { Data($0.utf8) }, newContents: new.map { Data($0.utf8) }, language: "rust")
    }

    func testDeletionsUseOldStateAndContextUsesNewState() async throws {
        // The same visible context is a comment on the old side and code on the new.
        let document = document("@@ -2,2 +2,2 @@\n-old\n+new\n fn shared() {}\n")
        let result = try await highlight(document, old: "/*\nold\nfn shared() {}\n*/\n",
                                         new: "// preface\nnew\nfn shared() {}\n")
        XCTAssertEqual(result.oldStatus, .highlighted)
        XCTAssertEqual(result.newStatus, .highlighted)
        let file = document.files[0].id
        XCTAssertEqual(result.lines[.init(file: file, side: .old, lineNumber: 2)]?.first?.color, .comment)
        XCTAssertEqual(result.lines[.init(file: file, side: .new, lineNumber: 3)]?.first?.color, .keyword)
        XCTAssertNil(result.lines[.init(file: file, side: .old, lineNumber: 3)])
    }

    func testMismatchInLaterHunkRejectsAllOfThatSide() async throws {
        let document = document("@@ -1 +1 @@\n-fn old() {}\n+fn new() {}\n@@ -3 +3 @@\n-fn gone() {}\n+fn added() {}\n")
        let result = try await highlight(document, old: "fn old() {}\n\nfn wrong() {}\n",
                                         new: "fn new() {}\n\nfn added() {}\n")
        XCTAssertEqual(result.oldStatus, .mismatch(lineNumber: 3))
        XCTAssertEqual(result.newStatus, .highlighted)
        XCTAssertTrue(result.lines.keys.allSatisfy { $0.side == .new })
        XCTAssertFalse(result.lines.isEmpty)
    }

    func testContextMismatchIsCheckedOnBothSides() async throws {
        let document = document("@@ -1,2 +1,2 @@\n fn context() {}\n-fn old() {}\n+fn new() {}\n")
        let result = try await highlight(document, old: "fn wrong() {}\nfn old() {}\n",
                                         new: "fn wrong() {}\nfn new() {}\n")
        XCTAssertEqual(result.oldStatus, .mismatch(lineNumber: 1))
        XCTAssertEqual(result.newStatus, .mismatch(lineNumber: 1))
        XCTAssertTrue(result.lines.isEmpty)
    }

    func testMissingLinesCanonicalEquivalenceAndFinalNewlineAreRejected() async throws {
        let document = document("@@ -1 +1 @@\n-let café = 1;\n+let café = 2;\n\\ No newline at end of file\n")
        let result = try await highlight(document, old: "let cafe\u{301} = 1;\n", new: "let café = 2;\n")
        XCTAssertEqual(result.oldStatus, .mismatch(lineNumber: 1))
        XCTAssertEqual(result.newStatus, .mismatch(lineNumber: 1))
        let valid = try await highlight(document, old: "let café = 1;\n", new: "let café = 2;")
        XCTAssertEqual(valid.oldStatus, .highlighted)
        XCTAssertEqual(valid.newStatus, .highlighted)
        let absent = try await highlight(document, old: "", new: nil)
        XCTAssertEqual(absent.oldStatus, .mismatch(lineNumber: 1))
        XCTAssertEqual(absent.newStatus, .missing)
    }

    func testCRLFAndAbsentSides() async throws {
        let document = document("@@ -0,0 +1 @@\r\n+fn added() {}\r\n")
        let result = try await highlight(document, old: nil, new: "fn added() {}\r\n")
        XCTAssertEqual(result.oldStatus, .missing)
        XCTAssertEqual(result.newStatus, .highlighted)
        XCTAssertFalse(result.lines.isEmpty)
        let deleted = self.document("@@ -1 +0,0 @@\n-fn removed() {}\n")
        let deletion = try await highlight(deleted, old: "fn removed() {}\n", new: nil)
        XCTAssertEqual(deletion.newStatus, .missing)
        XCTAssertFalse(deletion.lines.isEmpty)
    }

    func testInvalidOversizedAndMalformedInputsHaveExplicitStatus() async throws {
        let document = document("@@ -1 +1 @@\n-old\n+new\n")
        let service = FullFileHighlighter()
        let result = try await service.highlights(document: document, file: document.files[0].id,
            oldContents: Data([0xFF]), newContents: Data(repeating: 32, count: FullFileHighlighter.maximumContentBytes + 1), language: "rust")
        XCTAssertEqual(result.oldStatus, .invalidUTF8)
        XCTAssertEqual(result.newStatus, .tooLarge)
        let unknown = try await service.highlights(document: document, file: document.files[0].id,
            oldContents: nil, newContents: nil, language: "unknown")
        XCTAssertEqual(unknown.oldStatus, .unsupportedLanguage)
        let malformed = self.document("@@ -1 +1 @@\n")
        let rejected = try await highlight(malformed, old: "", new: "")
        XCTAssertEqual(rejected.oldStatus, .unavailable)
        XCTAssertTrue(rejected.lines.isEmpty)
    }
}
