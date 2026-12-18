@testable import DiffHighlighting
import DiffModel
import Foundation
import SwiftTreeSitter
import XCTest

final class CapturePaletteTests: XCTestCase {
    func testPaletteMatchesPerTokenResolutionIncludingRustLiterals() throws {
        for language in [HighlightLanguage.swift, .rust] {
            let source = language == .swift
                ? "struct Café { let value = 42; func greet() { print(\"hello 😀\") } }"
                : "fn main() { let value = 42; let pi = 3.14; let flag = true; println!(\"hello\"); }"
            let parser = Parser()
            try parser.setLanguage(language.treeSitterLanguage)
            let tree = try XCTUnwrap(parser.parse(source))
            let root = try XCTUnwrap(tree.rootNode)
            let query = try language.compileHighlightQuery()
            let palette = CapturePalette(query)
            let context = SwiftTreeSitter.Predicate.Context(string: source)
            let captures = query.execute(node: root, in: tree).resolve(with: context).flatMap(\.captures)
            XCTAssertFalse(captures.isEmpty)
            for capture in captures {
                XCTAssertEqual(palette.color(for: capture),
                               SyntaxColor.capture(capture.name ?? "", nodeType: capture.node.nodeType))
            }
            XCTAssertTrue(captures.contains { palette.color(for: $0) == .number })
        }
    }
}
