import DiffHighlighting
import DiffModel
import Foundation
import XCTest

@MainActor
final class HunkHighlightingTests: XCTestCase {
    private func document(_ patch: String, path: String = "file.rs") -> DiffDocument {
        DiffDocument(files: [.init(oldPath: path, newPath: path, status: .modified, source: .patch(patch))])
    }

    func testRule1ParsesEachSideAloneAndHighlightsValidHunks() async throws {
        let patch = """
        @@ -10,3 +10,3 @@
         pub fn compute(x: usize) -> usize {
        -    let old_val = x + 1;
        +    let new_val = x + 2;
             return new_val;
        """
        let doc = document(patch)
        let result = try await HunkHighlighter().highlights(document: doc, file: doc.files[0].id, language: "rust")
        XCTAssertEqual(result.oldStatus, .missing)
        XCTAssertEqual(result.newStatus, .missing)
        let file = doc.files[0].id

        let deletedLine = try XCTUnwrap(result.lines[.init(file: file, side: .old, lineNumber: 11)])
        XCTAssertTrue(deletedLine.contains { $0.color == .keyword })
        XCTAssertTrue(deletedLine.contains { $0.color == .number })

        let addedLine = try XCTUnwrap(result.lines[.init(file: file, side: .new, lineNumber: 11)])
        XCTAssertTrue(addedLine.contains { $0.color == .keyword })
        XCTAssertTrue(addedLine.contains { $0.color == .number })

        let contextLine = try XCTUnwrap(result.lines[.init(file: file, side: .new, lineNumber: 10)])
        XCTAssertTrue(contextLine.contains { $0.color == .keyword })
        XCTAssertNil(result.lines[.init(file: file, side: .old, lineNumber: 10)])
    }

    func testRule1DropsCapturesSpanningLineBreak() async throws {
        // YAML plain scalars can span lines without explicit delimiters.
        // The multi-line scalar capture must be dropped while single-line lines stay coloured.
        let lines = [
            "enabled: true",
            "title: first line",
            "  second line of scalar",
            "count: 42",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: lines, language: .yaml)
        assertColor(result, line: 1, sourceLine: lines[0], token: "true", color: .constant)
        assertColor(result, line: 4, sourceLine: lines[3], token: "42", color: .number)
        // Line 2's value spanning onto line 3 must not colour line 3 from line 2's capture.
        XCTAssertTrue(result[3].isEmpty, "Expected multi-line scalar capture to be dropped, got: \(result[3])")
    }

    func testRule2MultilineDelimitersLeaveHunkPlainPerLanguage() async throws {
        let cases: [(HighlightLanguage, [String], String)] = [
            (.python, ["def ok():", "    text = \"\"\"start", "    return True"], "Python triple double quote"),
            (.python, ["def ok():", "    text = '''start", "    return True"], "Python triple single quote"),
            (.starlark, ["def ok():", "    text = \"\"\"start", "    return True"], "Starlark triple double quote"),
            (.starlark, ["def ok():", "    text = '''start", "    return True"], "Starlark triple single quote"),
            (.swift, ["func ok() {", "    let s = \"\"\"", "    return"], "Swift triple quote"),
            (.swift, ["/* comment", "func ok() {}"], "Swift block comment opener"),
            (.swift, ["still comment */", "func ok() {}"], "Swift block comment closer"),
            (.rust, ["/* comment", "fn ok() {}"], "Rust block comment opener"),
            (.rust, ["still comment */", "fn ok() {}"], "Rust block comment closer"),
            (.rust, ["let s = r\"raw\";", "fn ok() {}"], "Rust raw string r\""),
            (.rust, ["let s = r#\"raw\"#;", "fn ok() {}"], "Rust raw string r#\""),
            (.rust, ["let s = br#\"bytes\"#;", "fn ok() {}"], "Rust byte raw string br#\""),
            (.rust, ["let s = cr#\"cstr\"#;", "fn ok() {}"], "Rust C raw string cr#\""),
            (.rust, ["    he said \"hi\"#;", "fn ok() {}"], "Rust raw string closer \"#"),
            (.typeScript, ["/* comment", "export const x = 1;"], "TypeScript block comment opener"),
            (.typeScript, ["end comment */", "export const x = 1;"], "TypeScript block comment closer"),
            (.typeScript, ["const msg = `hello`;", "export const x = 1;"], "TypeScript backtick"),
            (.tsx, ["/* comment", "const el = <div/>;"], "TSX block comment opener"),
            (.tsx, ["const msg = `hello`;", "const el = <div/>;"], "TSX backtick"),
            (.markdown, ["# Title", "```rust", "fn main() {}"], "Markdown backtick fence"),
            (.markdown, ["# Title", "~~~python", "def f(): pass"], "Markdown tilde fence"),
            (.markdown, ["# Title", "<!-- hidden", "text -->"], "Markdown HTML comment"),
            (.yaml, ["enabled: true", "notes: |", "  some text"], "YAML literal block scalar"),
            (.yaml, ["enabled: true", "summary: >-", "  folded text"], "YAML folded block scalar"),
            (.yaml, ["enabled: true", "desc: \"unclosed", "  continued\""], "YAML multi-line double quote"),
        ]

        let highlighter = HunkHighlighter()
        for (language, lines, description) in cases {
            let result = try await highlighter.highlightHunk(lines: lines, language: language)
            XCTAssertTrue(result.spans.isEmpty, "Expected plain hunk for \(description), got \(result.spans)")
        }
    }

    func testRule2And3RustSafeStringsAndCharLiteralsStillHighlight() async throws {
        // Strings ending in `r"`, starting with `"#`, escaped quotes, and char literal `'"'`
        // must NOT trigger false-positive raw-string or unbalanced-quote suppression.
        let lines = [
            "pub fn check(ch: char) -> bool {",
            "    let label = \"error\";",
            "    let tag = \"#heading\";",
            "    let escaped = \"say \\\"parser\\\"\";",
            "    ch == '\"' && !label.is_empty() && !tag.is_empty() && !escaped.is_empty()",
            "}",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: lines, language: .rust)
        assertColor(result, line: 1, sourceLine: lines[0], token: "fn", color: .keyword)
        assertColor(result, line: 2, sourceLine: lines[1], token: "\"error\"", color: .string)
        assertColor(result, line: 3, sourceLine: lines[2], token: "\"#heading\"", color: .string)
        assertColor(result, line: 4, sourceLine: lines[3], token: "let", color: .keyword)
        assertColor(result, line: 5, sourceLine: lines[4], token: "'\"'", color: .string)
    }

    func testRule3RustUnbalancedQuoteLeavesHunkPlain() async throws {
        let openerOnly = [
            "let text = \"starts here",
            "let count = 42;",
        ]
        let closerOnly = [
            "ends here\";",
            "pub fn after() {}",
        ]
        let highlighter = HunkHighlighter()
        let openerResult = try await highlighter.highlightHunk(lines: openerOnly, language: .rust)
        let closerResult = try await highlighter.highlightHunk(lines: closerOnly, language: .rust)
        XCTAssertTrue(openerResult.spans.isEmpty)
        XCTAssertTrue(closerResult.spans.isEmpty)
    }

    func testRule2DelimiterDeletedOnOldSideAlsoSuppressesNewSide() async throws {
        // Deleting a closing `*/` means the new side is now inside an open block comment.
        let patch = """
        @@ -20,3 +20,2 @@
        -still comment */
         pub fn looks_like_code() -> usize {
             return 42;
        """
        let doc = document(patch)
        let result = try await HunkHighlighter().highlights(document: doc, file: doc.files[0].id, language: "rust")
        XCTAssertTrue(result.lines.isEmpty, "Deleting a closing delimiter must leave the whole hunk plain")
    }

    func testRule4ParseErrorRegionIsPlainAndThresholdSuppressesWholeHunk() async throws {
        let highlighter = HunkHighlighter()

        // Small parse error (stray `}` at end of mid-function hunk, well under 20% of non-ws bytes):
        // valid statements keep colour, error region itself is plain.
        let smallError = [
            "    let first_value: usize = 100;",
            "    let second_value: usize = first_value + 200;",
            "    let third_value: usize = second_value * 3;",
            "}",
        ]
        let partial = try await highlighter.highlightHunk(lines: smallError, language: .rust)
        assertColor(partial, line: 1, sourceLine: smallError[0], token: "let", color: .keyword)
        assertColor(partial, line: 2, sourceLine: smallError[1], token: "200", color: .number)
        XCTAssertTrue(partial[4].isEmpty, "Stray closing brace error region must be plain")

        // Prose with >20% parse error coverage leaves the entire hunk plain.
        let mostlyErrors = [
            "This prose describes how the diff viewer",
            "handles missing full file contents cleanly",
            "when a hunk begins inside a long comment.",
            "let ok = 1;",
        ]
        let suppressed = try await highlighter.highlightHunk(lines: mostlyErrors, language: .rust)
        XCTAssertTrue(suppressed.spans.isEmpty, "Expected >20% parse-error hunk to be completely plain")
    }

    func testPythonIndentedHunkHighlightsWithoutTopLevelIndentError() async throws {
        let lines = [
            "        total = 0",
            "        for item in items:",
            "            if item > 0:",
            "                total += item",
            "        return total",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: lines, language: .python)
        assertColor(result, line: 1, sourceLine: lines[0], token: "0", color: .number)
        assertColor(result, line: 2, sourceLine: lines[1], token: "for", color: .keyword)
        assertColor(result, line: 5, sourceLine: lines[4], token: "return", color: .keyword)
    }

    func testDiffHighlighterUsesFullFileWhenValidAndFallsBackPerSideWhenRejectedOrMissing() async throws {
        let patch = """
        @@ -2,2 +2,2 @@
        -let old_val = 1;
        +let new_val = 2;
         pub fn shared() {}
        """
        let doc = document(patch)
        let file = doc.files[0].id
        let highlighter = DiffHighlighter()

        // 1. Both sides missing -> hunk-only colours both sides while preserving `.missing` status.
        let missing = try await highlighter.highlights(document: doc, file: file,
                                                       oldContents: nil, newContents: nil, language: "rust")
        XCTAssertEqual(missing.oldStatus, .missing)
        XCTAssertEqual(missing.newStatus, .missing)
        XCTAssertEqual(missing.lines[.init(file: file, side: .old, lineNumber: 2)]?.first?.color, .keyword)
        XCTAssertEqual(missing.lines[.init(file: file, side: .new, lineNumber: 2)]?.first?.color, .keyword)

        // 2. Old side valid (inside block comment!), new side mismatched ->
        // old side uses full-file comment colour, new side falls back to hunk-only and reports `.mismatch`.
        let oldValid = Data("/*\nlet old_val = 1;\npub fn shared() {}\n*/\n".utf8)
        let newWrong = Data("// wrong\nlet WRONG = 2;\npub fn shared() {}\n".utf8)
        let mixed = try await highlighter.highlights(document: doc, file: file,
                                                     oldContents: oldValid, newContents: newWrong, language: "rust")
        XCTAssertEqual(mixed.oldStatus, .highlighted)
        XCTAssertEqual(mixed.newStatus, .mismatch(lineNumber: 2))
        XCTAssertEqual(mixed.lines[.init(file: file, side: .old, lineNumber: 2)]?.first?.color, .comment)
        XCTAssertEqual(mixed.lines[.init(file: file, side: .new, lineNumber: 2)]?.first?.color, .keyword)

        // 3. Oversized side (> 2 MiB) falls back to hunk-only while preserving `.tooLarge`.
        let huge = Data(repeating: 32, count: FullFileHighlighter.maximumContentBytes + 1)
        let oversized = try await highlighter.highlights(document: doc, file: file,
                                                         oldContents: huge, newContents: nil, language: "rust")
        XCTAssertEqual(oversized.oldStatus, .tooLarge)
        XCTAssertEqual(oversized.newStatus, .missing)
        XCTAssertEqual(oversized.lines[.init(file: file, side: .old, lineNumber: 2)]?.first?.color, .keyword)
    }

    func testUnsupportedLanguageAndUnavailableFileReturnEmpty() async throws {
        let doc = document("@@ -1 +1 @@\n-old\n+new\n")
        let file = doc.files[0].id
        let hunk = HunkHighlighter()
        let diff = DiffHighlighter()

        let unknownHunk = try await hunk.highlights(document: doc, file: file, language: "unknown")
        XCTAssertEqual(unknownHunk.oldStatus, .unsupportedLanguage)
        XCTAssertTrue(unknownHunk.lines.isEmpty)

        let unknownDiff = try await diff.highlights(document: doc, file: file,
                                                    oldContents: nil, newContents: nil, language: "unknown")
        XCTAssertEqual(unknownDiff.oldStatus, .unsupportedLanguage)
        XCTAssertTrue(unknownDiff.lines.isEmpty)

        let malformed = document("@@ -1 +1 @@\n")
        let rejected = try await hunk.highlights(document: malformed, file: malformed.files[0].id, language: "rust")
        XCTAssertEqual(rejected.oldStatus, .unavailable)
        XCTAssertTrue(rejected.lines.isEmpty)
    }

    func testMarkdownSingleLineInlineHighlightsAndMultilineEmphasisDrops() async throws {
        let lines = [
            "# Heading",
            "Use *emphasis*, **strong**, and `code` with [link](https://example.com).",
            "Span *starts here",
            "and ends here* cleanly.",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: lines, language: .markdown)
        assertColor(result, line: 1, sourceLine: lines[0], token: "Heading", color: .heading)
        assertColor(result, line: 2, sourceLine: lines[1], token: "emphasis", color: .emphasis)
        assertColor(result, line: 2, sourceLine: lines[1], token: "strong", color: .strong)
        assertColor(result, line: 2, sourceLine: lines[1], token: "code", color: .string)
        assertColor(result, line: 2, sourceLine: lines[1], token: "https://example.com", color: .link)
        XCTAssertFalse(result[3].contains { $0.color == .emphasis }, "Multi-line emphasis capture must be dropped, got: \(result[3])")
        XCTAssertFalse(result[4].contains { $0.color == .emphasis }, "Multi-line emphasis capture must be dropped, got: \(result[4])")
    }

    func testUTF8EmojiCRLFBlankHunkAndCancellation() async throws {
        let highlighter = HunkHighlighter()
        let empty = try await highlighter.highlightHunk(lines: [], language: .rust)
        XCTAssertEqual(empty.lineCount, 0)

        let blank = try await highlighter.highlightHunk(lines: ["", "   ", "\t"], language: .python)
        XCTAssertEqual(blank.lineCount, 3)
        XCTAssertTrue(blank.spans.isEmpty)

        let crlf = [
            "let text = \"👩🏽‍💻e\u{301}\";\tlet count = 42;\r",
            "// café\r",
        ]
        let result = try await highlighter.highlightHunk(lines: crlf, language: .rust)
        XCTAssertEqual(result.lineCount, 2)
        assertColor(result, line: 1, sourceLine: "let text = \"👩🏽‍💻e\u{301}\";\tlet count = 42;", token: "42", color: .number)
        assertColor(result, line: 1, sourceLine: "let text = \"👩🏽‍💻e\u{301}\";\tlet count = 42;", token: "👩🏽‍💻e\u{301}", color: .string)
        assertColor(result, line: 2, sourceLine: "// café", token: "// café", color: .comment)

        let cancelled = Task {
            withUnsafeCurrentTask { $0?.cancel() }
            return try await highlighter.highlightHunk(lines: ["fn main() {}"], language: .rust)
        }
        do {
            _ = try await cancelled.value
            XCTFail("Expected CancellationError")
        } catch is CancellationError {}
    }
}
