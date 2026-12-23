import DiffHighlighting
import DiffModel
import Foundation
import SwiftTreeSitter
import XCTest

@MainActor
final class ProtoHighlightingTests: XCTestCase {
    private func lines(of fixture: Data) throws -> [String] {
        try XCTUnwrap(String(data: fixture, encoding: .utf8)).components(separatedBy: "\n")
    }

    /// Asserts the colour of `token` on the first line containing `marker`.
    private func expect(_ result: FileSyntaxHighlights, _ source: [String], _ marker: String,
                        _ token: String, _ color: SyntaxColor,
                        file: StaticString = #filePath, line: UInt = #line) {
        guard let index = source.firstIndex(where: { $0.contains(marker) }) else {
            return XCTFail("No line containing \(marker)", file: file, line: line)
        }
        assertColor(result, line: index + 1, sourceLine: source[index], token: token, color: color,
                    file: file, lineNumber: line)
    }

    private func parsesCleanly(_ data: Data) throws -> Bool {
        let parser = Parser()
        try parser.setLanguage(HighlightLanguage.proto.treeSitterLanguage)
        let tree = try XCTUnwrap(parser.parse(XCTUnwrap(String(data: data, encoding: .utf8))))
        return try !XCTUnwrap(tree.rootNode).hasError
    }

    func testProto3FixtureColoursDeclarations() async throws {
        let data = try loadFixture("sample.proto")
        XCTAssertTrue(try parsesCleanly(data))
        let source = try lines(of: data)
        let result = try await FullFileHighlighter().highlight(contents: data, language: .proto)

        expect(result, source, "syntax =", "syntax", .keyword)
        expect(result, source, "syntax =", "\"proto3\"", .string)
        expect(result, source, "package ", "package", .keyword)
        expect(result, source, "import public", "public", .keyword)
        expect(result, source, "import \"google", "\"google/protobuf/timestamp.proto\"", .string)
        expect(result, source, "Everything a client", "// Everything a client shows for one card.", .comment)
        expect(result, source, "Labels keep", "Labels keep their insertion order.", .comment)
        expect(result, source, "enum CardState", "enum", .keyword)
        expect(result, source, "enum CardState", "CardState", .type)
        expect(result, source, "CARD_STATE_OPEN", "CARD_STATE_OPEN", .constant)
        expect(result, source, "message Card {", "message", .keyword)
        expect(result, source, "message Card {", "Card", .type)
        expect(result, source, "string title", "string", .type)
        expect(result, source, "string title", "title", .property)
        expect(result, source, "string title", "2", .number)
        expect(result, source, "repeated string", "repeated", .keyword)
        expect(result, source, "map<string", "map", .keyword)
        expect(result, source, "deprecated = true", "true", .constant)
        expect(result, source, "oneof owner", "oneof", .keyword)
        expect(result, source, "service CardService", "service", .keyword)
        expect(result, source, "rpc CreateCard", "rpc", .keyword)
        expect(result, source, "rpc CreateCard", "CreateCard", .function)
        expect(result, source, "rpc CreateCard", "returns", .keyword)
        expect(result, source, "rpc WatchCards", "stream", .keyword)
    }

    func testProto2FixtureColoursDeclarations() async throws {
        let data = try loadFixture("sample_proto2.proto")
        XCTAssertTrue(try parsesCleanly(data))
        let source = try lines(of: data)
        let result = try await FullFileHighlighter().highlight(contents: data, language: .proto)

        expect(result, source, "syntax =", "\"proto2\"", .string)
        expect(result, source, "import ", "import", .keyword)
        expect(result, source, "required int32", "required", .keyword)
        expect(result, source, "required int32", "int32", .type)
        expect(result, source, "optional string", "optional", .keyword)
        expect(result, source, "optional string", "\"unnamed\"", .string)
        expect(result, source, "optional float", "0.5", .number)
        expect(result, source, "repeated sint64", "repeated", .keyword)
        expect(result, source, "oneof target", "oneof", .keyword)
        expect(result, source, "extensions 100", "extensions", .keyword)
        expect(result, source, "extend Record", "extend", .keyword)
        expect(result, source, "service RecordService", "service", .keyword)
        expect(result, source, "rpc Push", "stream", .keyword)
    }

    func testProtoExtensionDispatchesWholeFilesAndHunksWithoutColouringMarkdownFences() async throws {
        XCTAssertEqual(HighlightLanguage(name: "proto"), .proto)

        let patch = "@@ -1 +1 @@\n-message Old {}\n+message New {}\n"
        let document = DiffDocument(files: [
            .init(oldPath: "a.proto", newPath: "a.proto", status: .modified, source: .patch(patch)),
        ])
        let file = document.files[0].id
        let hunkOnly = try await DiffHighlighter().highlights(document: document, file: file,
                                                              oldContents: nil, newContents: nil, language: "proto")
        XCTAssertEqual(hunkOnly.newStatus, .missing)
        for side in [DiffSide.old, .new] {
            XCTAssertEqual(hunkOnly.lines[.init(file: file, side: side, lineNumber: 1)]?.first?.color, .keyword)
        }

        let fence = Data("```proto\nmessage Card {}\n```\n".utf8)
        let markdown = try await FullFileHighlighter().highlight(contents: fence, language: .markdown)
        XCTAssertFalse(markdown[2].contains { $0.color == .keyword || $0.color == .type })
    }

    func testHunkStartingInsideMessageIsHighlighted() async throws {
        let hunk = [
            "  string title = 2;",
            "  int64 priority = 3 [deprecated = true];",
            "  repeated string labels = 5;",
            "  bool archived = 4;",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: hunk, language: .proto)
        assertColor(result, line: 1, sourceLine: hunk[0], token: "string", color: .type)
        assertColor(result, line: 2, sourceLine: hunk[1], token: "priority", color: .property)
        assertColor(result, line: 3, sourceLine: hunk[2], token: "repeated", color: .keyword)
        assertColor(result, line: 4, sourceLine: hunk[3], token: "4", color: .number)
    }

    func testHunkStartingInsideServiceIsHighlighted() async throws {
        let hunk = [
            "  // Reads one card.",
            "  rpc GetCard(GetCardRequest) returns (Card);",
            "  rpc WatchCards(ListCardsRequest) returns (stream Card);",
            "}",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: hunk, language: .proto)
        assertColor(result, line: 1, sourceLine: hunk[0], token: hunk[0].trimmingCharacters(in: .whitespaces), color: .comment)
        assertColor(result, line: 2, sourceLine: hunk[1], token: "rpc", color: .keyword)
        assertColor(result, line: 2, sourceLine: hunk[1], token: "GetCardRequest", color: .type)
        assertColor(result, line: 3, sourceLine: hunk[2], token: "stream", color: .keyword)
    }

    func testHunkEndingOneBlockAndOpeningAnotherIsHighlighted() async throws {
        let highlighter = HunkHighlighter()

        let enumTail = [
            "  COLUMN_DOING = 1;",
            "  COLUMN_DONE = 2;",
            "}",
            "",
            "message Board {",
            "  string id = 1;",
        ]
        let enumResult = try await highlighter.highlightHunk(lines: enumTail, language: .proto)
        assertColor(enumResult, line: 1, sourceLine: enumTail[0], token: "COLUMN_DOING", color: .constant)
        assertColor(enumResult, line: 5, sourceLine: enumTail[4], token: "message", color: .keyword)
        assertColor(enumResult, line: 6, sourceLine: enumTail[5], token: "string", color: .type)

        let oneofTail = [
            "    uint64 team = 5;",
            "  }",
            "  repeated Card cards = 2;",
            "}",
        ]
        let oneofResult = try await highlighter.highlightHunk(lines: oneofTail, language: .proto)
        assertColor(oneofResult, line: 1, sourceLine: oneofTail[0], token: "uint64", color: .type)
        assertColor(oneofResult, line: 3, sourceLine: oneofTail[2], token: "repeated", color: .keyword)
    }

    func testHunkReopensEnumInsideNestedMessages() async throws {
        for depth in 0...3 {
            let hunk = [
                "    STATUS_UNKNOWN = 0;",
                "    STATUS_READY = 1;",
                "  }",
                "  string title = 2;",
            ] + Array(repeating: "}", count: depth)
            let result = try await HunkHighlighter().highlightHunk(lines: hunk, language: .proto)
            assertColor(result, line: 1, sourceLine: hunk[0], token: "STATUS_UNKNOWN", color: .constant)
            assertColor(result, line: 2, sourceLine: hunk[1], token: "STATUS_READY", color: .constant)
            assertColor(result, line: 4, sourceLine: hunk[3], token: "title", color: .property)
        }
    }

    func testHunkReopensRPCInsideService() async throws {
        let hunk = [
            "    option deprecated = true;",
            "  }",
            "  rpc ListCards(ListCardsRequest) returns (Card);",
            "  rpc WatchCards(ListCardsRequest) returns (stream Card);",
            "}",
        ]
        let result = try await HunkHighlighter().highlightHunk(lines: hunk, language: .proto)
        assertColor(result, line: 1, sourceLine: hunk[0], token: "option", color: .keyword)
        assertColor(result, line: 3, sourceLine: hunk[2], token: "rpc", color: .keyword)
        assertColor(result, line: 4, sourceLine: hunk[3], token: "stream", color: .keyword)
    }

    func testSyntheticBracesIgnoreQuotedAndCommentedDelimiters() async throws {
        let fields = [
            #"  string title = 1 [default = "} \" { //"];"#,
            #"  string label = 2 [default = '} \' { //'];"#,
            "  // } { ] )",
            "  bool archived = 3;",
        ]
        // Exercise both synthetic closing and reopening with the same lexical edge cases.
        for hunk in [["message Card {"] + fields, fields + ["}"]] {
            let result = try await HunkHighlighter().highlightHunk(lines: hunk, language: .proto)
            let fieldLine = hunk.count - (hunk.last == "}" ? 1 : 0)
            assertColor(result, line: fieldLine, sourceLine: "  bool archived = 3;",
                        token: "archived", color: .property)
        }
    }

    func testHunkCrossingBlockCommentDelimiterStaysPlain() async throws {
        let highlighter = HunkHighlighter()
        for hunk in [["/* Card", "message Card {}"], [" ends here */", "message Card {}"]] {
            let result = try await highlighter.highlightHunk(lines: hunk, language: .proto)
            XCTAssertTrue(result.spans.isEmpty, "\(hunk)")
        }
    }

    func testMalformedEditsKeepSurroundingColourOrStayPlain() async throws {
        let highlighter = HunkHighlighter()
        let halfTyped = [
            "message Card {",
            "  string id = 1;",
            "  string title = ",
            "  int32 = 3;",
            "  bool archived = 4;",
            "}",
        ]
        let partial = try await highlighter.highlightHunk(lines: halfTyped, language: .proto)
        assertColor(partial, line: 1, sourceLine: halfTyped[0], token: "message", color: .keyword)
        assertColor(partial, line: 2, sourceLine: halfTyped[1], token: "string", color: .type)
        assertColor(partial, line: 5, sourceLine: halfTyped[4], token: "archived", color: .property)

        let prose = ["this is not protocol buffers at all,", "just a paragraph of ordinary prose ???"]
        let plain = try await highlighter.highlightHunk(lines: prose, language: .proto)
        XCTAssertTrue(plain.spans.isEmpty, "\(plain.spans)")

        // Whole files never fail on a broken edit.
        for broken in ["message Card {\n  string title = \n", "}}}}\n{{{{\n", "syntax = \"proto3\n\u{0};;;"] {
            let result = try await FullFileHighlighter().highlight(contents: Data(broken.utf8), language: .proto)
            XCTAssertEqual(result.lineCount, broken.utf8.split(separator: 10).count, broken.debugDescription)
        }
    }
}
