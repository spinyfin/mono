import DiffHighlighting
import DiffModel
import Foundation
import XCTest

final class SyntaxContextParserTests: XCTestCase {
    func testShortFunctionsAcrossCodeLanguages() async throws {
        let examples: [(HighlightLanguage, String)] = [
            (.rust, "// reason\n#[test]\nfn check() {\n    let value = 1;\n    assert_eq!(value, 1);\n}\n"),
            (.swift, "// reason\nfunc check() {\n    let value = 1\n    assert(value == 1)\n}\n"),
            (.python, "# reason\n@fixture\ndef check():\n    value = 1\n    assert value == 1\n"),
            (.starlark, "# reason\ndef check():\n    value = 1\n    print(value)\n"),
            (.typeScript, "// reason\nfunction check() {\n    const value = 1;\n    return value;\n}\n"),
            (.tsx, "// reason\nfunction Check() {\n    const value = 1;\n    return <div>{value}</div>;\n}\n"),
        ]
        let parser = FullFileHighlighter()
        for (language, source) in examples {
            let highlights = try await parser.highlight(contents: Data(source.utf8), language: language)
            let context = try XCTUnwrap(highlights.context, language.rawValue)
            let change = source.split(separator: "\n", omittingEmptySubsequences: false)
                .firstIndex { $0.contains("value = 1") }! + 1
            let ranges = context.ranges(changed: [change..<(change + 1)], lineBudget: 20)
            XCTAssertEqual(ranges.first?.lowerBound, 1, "leading comment/attribute: \(language)")
            XCTAssertTrue(ranges.contains { $0.contains(change + 1) }, "complete function: \(language)")
        }
    }

    func testStructuredDataAndMarkdown() async throws {
        let examples: [(HighlightLanguage, String, Int)] = [
            (.yaml, "settings:\n  enabled: true\n  count: 3\n", 2),
            (.proto, "syntax = \"proto3\";\nmessage Item {\n  string name = 1;\n  int32 count = 2;\n}\n", 3),
            (.markdown, "# Heading\n\nA paragraph that\ncontinues here.\n", 4),
        ]
        let parser = FullFileHighlighter()
        for (language, source, change) in examples {
            let highlights = try await parser.highlight(contents: Data(source.utf8), language: language)
            let context = try XCTUnwrap(highlights.context)
            let ranges = context.ranges(changed: [change..<(change + 1)], lineBudget: 20)
            XCTAssertTrue(ranges.contains { $0.contains(change) && $0.count > 1 }, "\(language)")
        }
    }

    func testLongMacroListShowsConditionAndFunction() async throws {
        let source = "// mirror flags\nfn publish(name: Flag) {\n    if matches!(\n        name,\n"
            + (0..<40).map { "        | Flag::Value\($0)\n" }.joined()
            + "    ) {\n        send();\n    }\n}\n"
        let highlights = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .rust)
        let context = try XCTUnwrap(highlights.context)
        let ranges = context.ranges(changed: [30..<31], lineBudget: 12)
        XCTAssertTrue(ranges.contains { $0.contains(2) }, "function is identifiable")
        XCTAssertTrue(ranges.contains { $0.contains(3) }, "condition opens before flag list")
        XCTAssertTrue(ranges.contains { $0.contains(4) }, "condition's argument identifies the list")
        XCTAssertFalse(ranges.contains { $0.contains(20) }, "long middle remains expandable")
    }

    func testBrokenRegionDoesNotProduceWindows() async throws {
        let source = "fn example() {\n    let = ;\n}\n"
        let highlights = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .rust)
        XCTAssertEqual(highlights.context?.ranges(changed: [2..<3], lineBudget: 20), [])
    }

    func testAttributesCannotPushTheDeclarationNameOutOfTheOpening() async throws {
        let source = "// reason\n@MainActor\n@available(macOS 14, *)\n@discardableResult\n@inlinable\nfunc decorated() -> Int {\n"
            + (0..<40).map { "    consume(\($0))\n" }.joined()
            + "    return 1\n}\n"
        let highlights = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .swift)
        let ranges = try XCTUnwrap(highlights.context).ranges(changed: [30..<31], lineBudget: 12)
        XCTAssertEqual(ranges.first?.lowerBound, 1)
        XCTAssertTrue(ranges.contains { $0.contains(6) }, "the function name remains visible after its attributes")
        XCTAssertFalse(ranges.contains { $0.contains(20) }, "the long body stays collapsed")
    }

    func testUnicodeAndCRLFKeepSourceLineNumbers() async throws {
        let source = "// 🐟\r\nfn example() {\r\n    let fish = \"🐟\";\r\n    send(fish);\r\n}\r\n"
        let highlights = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .rust)
        XCTAssertEqual(highlights.context?.ranges(changed: [3..<4], lineBudget: 20), [1..<6])
    }
}
