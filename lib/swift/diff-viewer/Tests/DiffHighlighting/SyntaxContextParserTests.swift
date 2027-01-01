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

    func testOneLineCallsDoNotStandInForTheStructureAroundThem() async throws {
        let filler = (0..<30).map { "    step(\($0))\n" }.joined()
        let rustFiller = (0..<30).map { "    step(\($0));\n" }.joined()
        try await assertContext(
            .starlark, "deps = [\n    \"a\",\n    requirement(\"x\"),\n    \"b\",\n]\n",
            change: "requirement", shows: ["deps = [", "\"b\"", "]"])
        try await assertContext(
            .swift, "func make() {\n" + filler + "    let items = [\n        item(\"a\"),\n        item(\"b\"),\n    ]\n}\n",
            change: "item(\"a\")", shows: ["let items", "item(\"b\")", "    ]"])
        try await assertContext(
            .rust, "fn build(value: u8) -> Item {\n" + rustFiller
                + "    Item {\n        name: value.to_string(),\n        count: 1,\n    }\n}\n",
            change: "to_string", shows: ["Item {", "count: 1", "    }"])
        try await assertContext(
            .rust, "fn act(&self) {\n" + rustFiller
                + "    if self.is_enabled()\n        && self.is_ready()\n        && self.is_idle() {\n        run();\n    }\n}\n",
            change: "is_ready", shows: ["if self.is_enabled()", "is_idle", "run();"])
    }

    func testChangedLoopHeaderInALongFunctionShowsTheLoop() async throws {
        let swift = (0..<30).map { "    step(\($0))\n" }.joined()
        let script = (0..<30).map { "    step(\($0));\n" }.joined()
        let body = (0..<30).map { "        use(\($0))\n" }.joined()
        let examples: [(HighlightLanguage, String, String)] = [
            (.swift, "func run() {\n" + swift + "    for item in items {\n" + body + "    }\n}\n", "for item"),
            (.swift, "func run() {\n" + swift + "    while ready {\n" + body + "    }\n}\n", "while ready"),
            (.swift, "func run() {\n" + swift + "    do {\n" + body + "    } catch {}\n}\n", "do {"),
            (.python, "def run():\n" + swift + "    with lock:\n" + body, "with lock"),
            (.python, "def run():\n" + swift + "    try:\n" + body + "    finally:\n        pass\n", "try:"),
            (.typeScript, "function run() {\n" + script + "    for (const item of items) {\n" + body + "    }\n}\n", "for (const"),
            (.typeScript, "function run() {\n" + script + "    while (ready) {\n" + body + "    }\n}\n", "while (ready"),
        ]
        for (language, source, header) in examples {
            try await assertContext(language, source, change: header, shows: [header, "use(0)"], hides: ["use(20)"])
        }
    }

    func testLongComputedPropertyIsADeclarationButAStoredPropertyIsNot() async throws {
        let rows = (0..<40).map { "            Text(\"\($0)\")\n" }.joined()
        try await assertContext(
            .swift, "struct Screen: View {\n    let title: String\n\n    var body: some View {\n        VStack {\n"
                + rows + "        }\n    }\n}\n",
            change: "Text(\"30\")", shows: ["var body", "VStack"], hides: ["Text(\"20\")"])
        let values = (0..<40).map { "        \"v\($0)\",\n" }.joined()
        try await assertContext(
            .swift, "struct Store {\n    let title: String\n\n\n\n    let items = [\n" + values + "    ]\n}\n",
            change: "v30", shows: ["struct Store", "let items"], hides: ["v20"])
    }

    func testTypeScriptAliasAndEnumAreDeclarations() async throws {
        let members = (0..<40).map { "    V\($0),\n" }.joined()
        try await assertContext(.typeScript, "enum Kind {\n" + members + "}\n",
                                change: "V30", shows: ["enum Kind"], hides: ["V20"])
        let fields = (0..<40).map { "    f\($0): string;\n" }.joined()
        try await assertContext(.typeScript, "type Record = {\n" + fields + "};\n",
                                change: "f30", shows: ["type Record"], hides: ["f20"])
    }

    func testCallbackDoesNotStandInForTheNamedFunctionAroundIt() async throws {
        let filler = (0..<30).map { "    step(\($0));\n" }.joined()
        for callback in ["useEffect(() => {", "load().then(value => {", "items.map(item => {"] {
            try await assertContext(
                .tsx, "function Panel() {\n" + filler + "    \(callback)\n        send();\n    });\n}\n",
                change: "send()", shows: ["function Panel", callback], hides: ["step(5)"])
        }
        try await assertContext(
            .tsx, "function Panel() {\n" + filler + "    const onClick = () => {\n" + filler + "        send();\n"
                + "    };\n}\n",
            change: "send()", shows: ["const onClick"], hides: ["function Panel"])
    }

    func testWrappedTSXComponentWithoutAnEnclosingDeclarationShowsItsOpening() async throws {
        let rows = (0..<30).map { "            <Row value={\($0)} />\n" }.joined()
        let source = "const Panel = forwardRef((props, ref) => {\n"
            + "    return (\n"
            + "        <section>\n"
            + rows
            + "        </section>\n"
            + "    );\n"
            + "});\n"
        try await assertContext(
            .tsx, source, change: "<Row value={20} />",
            shows: ["const Panel = forwardRef", "<Row value={0} />"],
            hides: ["<Row value={10} />"])
    }

    func testCallbackWithoutAnEnclosingDeclarationShowsItsOpening() async throws {
        let body = (0..<30).map { "        step(\($0));\n" }.joined()
        try await assertContext(
            .tsx, "it(\"renders the panel\", () => {\n" + body + "});\n",
            change: "step(20)", shows: ["it(\"renders the panel\""],
            hides: ["step(10)"])
    }

    func testCommentLongerThanTheBudgetKeepsOnlyTheLinesNearestTheDeclaration() async throws {
        let comment = (0..<40).map { "// reason \($0);\n" }.joined()
        let body = (0..<30).map { "    step(\($0));\n" }.joined()
        try await assertContext(.rust, comment + "#[inline]\nfn run() {\n" + body + "}\n",
                                change: "step(20)", shows: ["reason 39;", "#[inline]", "fn run"],
                                hides: ["reason 0;", "reason 20;"])
    }

    func testTrailingCommentDoesNotAttachToTheNextStatement() async throws {
        let source = "fn run() {\n    let x = 1; // note\n    let y =\n        2;\n}\n"
        let highlights = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: .rust)
        XCTAssertEqual(highlights.context?.piece(containing: 4..<5)?.lines, 3..<5)
    }

    func testContextIsCollectedOnlyWhenRequestedAndSurvivesLaterPlainRequests() async throws {
        let highlighter = FullFileHighlighter()
        let source = Data("fn run() {\n    send();\n}\n".utf8)
        let plain = try await highlighter.highlight(contents: source, language: .rust, includingContext: false)
        XCTAssertNil(plain.context)
        let full = try await highlighter.highlight(contents: source, language: .rust)
        XCTAssertNotNil(full.context)
        let later = try await highlighter.highlight(contents: source, language: .rust, includingContext: false)
        XCTAssertEqual(later.context, full.context)
    }

    /// Selects context for the line containing `change` and checks which of the
    /// source lines, named by a fragment of their text, it includes.
    private func assertContext(_ language: HighlightLanguage, _ source: String, change: String,
                               shows: [String], hides: [String] = [],
                               file: StaticString = #filePath, line: UInt = #line) async throws {
        let lines = source.split(separator: "\n", omittingEmptySubsequences: false)
        func number(_ fragment: String) throws -> Int {
            try XCTUnwrap(lines.firstIndex { $0.contains(fragment) }, fragment, file: file, line: line) + 1
        }
        let highlights = try await FullFileHighlighter().highlight(contents: Data(source.utf8), language: language)
        let context = try XCTUnwrap(highlights.context, file: file, line: line)
        let changed = try number(change)
        let ranges = context.ranges(changed: [changed..<(changed + 1)], lineBudget: 12)
        for fragment in shows {
            let shown = try number(fragment)
            XCTAssertTrue(ranges.contains { $0.contains(shown) },
                          "\(language) should show \(fragment): \(ranges)", file: file, line: line)
        }
        for fragment in hides {
            let hidden = try number(fragment)
            XCTAssertFalse(ranges.contains { $0.contains(hidden) },
                           "\(language) should hide \(fragment): \(ranges)", file: file, line: line)
        }
    }
}
