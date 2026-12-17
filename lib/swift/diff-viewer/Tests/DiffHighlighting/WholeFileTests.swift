import DiffHighlighting
import DiffModel
import Foundation
import XCTest

@MainActor
final class WholeFileTests: XCTestCase {
    func testSupportedLanguagesProduceSemanticSpans() async throws {
        let highlighter = FullFileHighlighter()
        let samples: [(HighlightLanguage, String, String, SyntaxColor)] = [
            (.rust, "pub fn main() {}", "fn", .keyword),
            (.swift, "public func greet() {}", "func", .keyword),
            (.typeScript, "interface User { name: string; }", "interface", .keyword),
            (.tsx, "const view = <span>Hello</span>;", "span", .tag),
            (.python, "def greet():\n    return True\n", "def", .keyword),
            (.starlark, "def greet():\n    return True\n", "def", .keyword),
            (.yaml, "enabled: true\n", "true", .constant),
        ]
        for (language, source, token, color) in samples {
            let result = try await highlighter.highlight(contents: Data(source.utf8), language: language)
            assertColor(result, line: 1, sourceLine: source.components(separatedBy: "\n")[0], token: token, color: color)
        }
    }

    func testMultilineConstructKeepsStateFromBeforeVisibleLine() async throws {
        let highlighter = FullFileHighlighter()
        let comment = "/* start\nfn not_a_function()\nend */\nfn real() {}\n"
        let rust = try await highlighter.highlight(contents: Data(comment.utf8), language: .rust)
        assertColor(rust, line: 2, sourceLine: "fn not_a_function()", token: "fn", color: .comment)
        assertColor(rust, line: 4, sourceLine: "fn real() {}", token: "fn", color: .keyword)
        let python = try await highlighter.highlight(contents: Data("value = \"\"\"start\nreturn False\nend\"\"\"\n".utf8), language: .python)
        assertColor(python, line: 2, sourceLine: "return False", token: "return", color: .string)
    }

    func testUTF8RangesPreserveEmojiCombiningMarksTabsAndCRLF() async throws {
        let source = "let text = \"👩🏽‍💻e\u{301}\";\tlet count = 42;\r\n\r\n// café\r\n"
        let result = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .rust)
        XCTAssertEqual(result.lineCount, 3)
        let first = source.components(separatedBy: "\r\n")[0]
        assertColor(result, line: 1, sourceLine: first, token: "42", color: .number)
        assertColor(result, line: 1, sourceLine: first, token: "👩🏽‍💻e\u{301}", color: .string)
        XCTAssertTrue(result[2].isEmpty)
        let lines = source.components(separatedBy: "\r\n")
        for number in 1...result.lineCount {
            let bytes = Array(lines[number - 1].utf8)
            var previousEnd = 0
            for span in result[number] {
                let start = Int(span.start)
                let end = start + Int(span.length)
                XCTAssertGreaterThanOrEqual(start, previousEnd)
                XCTAssertLessThanOrEqual(end, bytes.count)
                XCTAssertGreaterThan(span.length, 0)
                XCTAssertNotNil(String(bytes: bytes[start..<end], encoding: .utf8))
                previousEnd = end
            }
        }
    }

    func testEmptyFinalNewlineInvalidUTF8AndSizeLimit() async throws {
        let highlighter = FullFileHighlighter()
        let empty = try await highlighter.highlight(contents: Data(), language: .rust)
        XCTAssertEqual(empty.lineCount, 0)
        let terminated = try await highlighter.highlight(contents: Data("// hello\n".utf8), language: .rust)
        let unterminated = try await highlighter.highlight(contents: Data("// hello".utf8), language: .rust)
        XCTAssertEqual(terminated, unterminated)
        for (data, expected) in [(Data([0xFF]), HighlightError.invalidUTF8),
                                 (Data(repeating: 32, count: FullFileHighlighter.maximumContentBytes + 1), .tooLarge)] {
            do {
                _ = try await highlighter.highlight(contents: data, language: .rust)
                XCTFail("Expected \(expected)")
            } catch let error as HighlightError {
                XCTAssertEqual(String(describing: error), String(describing: expected))
            }
        }
    }
}

func assertColor(_ result: FileSyntaxHighlights, line: Int, sourceLine: String, token: String,
                 color: SyntaxColor, file: StaticString = #filePath, lineNumber: UInt = #line) {
    guard let range = sourceLine.range(of: token) else {
        XCTFail("Missing token \(token)", file: file, line: lineNumber)
        return
    }
    let start = sourceLine[..<range.lowerBound].utf8.count
    let end = sourceLine[..<range.upperBound].utf8.count
    for offset in start..<end {
        let actual = result[line].first { Int($0.start) <= offset && offset < Int($0.start + $0.length) }?.color
        XCTAssertEqual(actual, color, "\(token) at byte \(offset)", file: file, line: lineNumber)
    }
}
