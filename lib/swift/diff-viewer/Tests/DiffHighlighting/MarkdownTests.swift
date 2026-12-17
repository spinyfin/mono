import DiffHighlighting
import DiffModel
import Foundation
import XCTest

@MainActor
final class MarkdownTests: XCTestCase {
    func testInlineAndFencedCodeKeepOriginalLineCoordinates() async throws {
        let source = """
        # A heading

        Use *emphasis*, **strong** and `code` with [link](https://example.com).

        ```rust
        /* start
        fn still_a_comment()
        */
        fn main() {}
        ```

        After the fence.
        """
        let result = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .markdown)
        let lines = source.components(separatedBy: "\n")
        assertColor(result, line: 1, sourceLine: lines[0], token: "A heading", color: .heading)
        assertColor(result, line: 3, sourceLine: lines[2], token: "emphasis", color: .emphasis)
        assertColor(result, line: 3, sourceLine: lines[2], token: "strong", color: .strong)
        assertColor(result, line: 3, sourceLine: lines[2], token: "code", color: .string)
        assertColor(result, line: 3, sourceLine: lines[2], token: "https://example.com", color: .link)
        assertColor(result, line: 7, sourceLine: lines[6], token: "fn", color: .comment)
        assertColor(result, line: 9, sourceLine: lines[8], token: "fn", color: .keyword)
        XCTAssertTrue(result[12].isEmpty)
    }

    func testFencesUseSupportedLanguagesAndAliases() async throws {
        let samples: [(String, String, String, SyntaxColor)] = [
            ("swift", "func hello() {}", "func", .keyword),
            ("ts", "interface User {}", "interface", .keyword),
            ("js", "const view = <span/>;", "span", .tag),
            ("python", "def hello(): pass", "def", .keyword),
            ("yaml", "enabled: true", "true", .constant),
            ("bzl", "def hello(): pass", "def", .keyword),
        ]
        let highlighter = FullFileHighlighter()
        for (language, code, token, color) in samples {
            let source = "Prefix 😀\n\n```\(language)\n\(code)\n```\n"
            let result = try await highlighter.highlight(contents: Data(source.utf8), language: .markdown)
            assertColor(result, line: 4, sourceLine: code, token: token, color: color)
        }
    }

    func testUnknownFenceStaysPlainAndDoesNotLeakIntoFollowingText() async throws {
        let source = "```unknown\nfn main() {}\n```\n\n*after*\n"
        let result = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .markdown)
        XCTAssertTrue(result[2].isEmpty)
        assertColor(result, line: 5, sourceLine: "*after*", token: "after", color: .emphasis)
    }

    func testMarkdownFenceHasInlineColorButDoesNotRecursivelyInjectCode() async throws {
        let source = "~~~~md\n**strong**\n```rust\nfn main() {}\n```\n~~~~\n"
        let result = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .markdown)
        assertColor(result, line: 2, sourceLine: "**strong**", token: "strong", color: .strong)
        XCTAssertTrue(result[4].isEmpty)
    }
}
