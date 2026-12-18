@testable import DiffHighlighting
import DiffModel
import Foundation
import SwiftTreeSitter
import XCTest

final class PaintCaptureTests: XCTestCase {
    func testPreparedCapturesPreservePaintingOrder() throws {
        let source = "struct Café { let value = 42; func greet() { print(\"hello 😀\") } }"
        let parser = Parser()
        try parser.setLanguage(HighlightLanguage.swift.treeSitterLanguage)
        let tree = try XCTUnwrap(parser.parse(source))
        let root = try XCTUnwrap(tree.rootNode)
        // Overlapping captures, nested names, @none, and unknown names exercise
        // precedence and clearing, not just a set of independent token colours.
        let query = try Query(language: HighlightLanguage.swift.treeSitterLanguage, data: Data("""
        (source_file) @comment
        (integer_literal) @none
        (integer_literal) @number
        (integer_literal) @number.special
        (integer_literal) @unknown
        (simple_identifier) @variable
        (simple_identifier) @function
        """.utf8))
        let captures = query.execute(node: root, in: tree)
            .resolve(with: SwiftTreeSitter.Predicate.Context(string: source)).flatMap(\.captures)
        XCTAssertGreaterThan(captures.count, 5)
        let original = captures.sorted()
        let prepared = captures.map { PaintCapture($0, palette: CapturePalette(query)) }
            .sorted(by: PaintCapture.precedes)
        XCTAssertEqual(prepared.map(\.range), original.map(\.range))
        XCTAssertEqual(prepared.map(\.color), original.map {
            SyntaxColor.capture($0.name ?? "", nodeType: $0.node.nodeType)
        })
    }
}
