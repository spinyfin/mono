import DiffHighlighting
import Foundation
import SwiftTreeSitter
import XCTest

final class GrammarTests: XCTestCase {
    private struct Sample {
        let source: String
        let expectedCapture: (namePrefix: String, text: String)
    }

    private static func sample(for language: HighlightLanguage) -> Sample {
        switch language {
        case .rust:
            Sample(
                source: """
                // Greeting helper
                pub fn greet(name: &str) -> String {
                    let count: usize = 42;
                    format!("hello {name}: {count}")
                }
                """,
                expectedCapture: ("keyword", "fn")
            )
        case .swift:
            Sample(
                source: """
                // Greeting helper
                public func greet(name: String) -> String {
                    let count = 42
                    return "hello \\(name): \\(count)"
                }
                """,
                expectedCapture: ("keyword", "func")
            )
        case .typeScript:
            Sample(
                source: """
                interface User {
                    readonly id: number;
                    name: string;
                }

                export function greet(user: User): string {
                    return `hello ${user.name}`;
                }
                """,
                expectedCapture: ("keyword", "interface")
            )
        case .tsx:
            Sample(
                source: """
                interface Props {
                    label: string;
                }

                export function Badge({ label }: Props) {
                    return <span className="badge">{label}</span>;
                }
                """,
                expectedCapture: ("tag", "span")
            )
        case .python:
            Sample(
                source: """
                # Greeting helper
                def greet(name: str) -> str:
                    count = 42
                    return f"hello {name}: {count}"
                """,
                expectedCapture: ("keyword", "def")
            )
        case .yaml:
            Sample(
                source: """
                # Service settings
                name: diff-viewer
                enabled: true
                retries: 3
                """,
                expectedCapture: ("boolean", "true")
            )
        case .markdown:
            Sample(
                source: """
                # Diff Viewer

                ```rust
                fn main() {}
                ```
                """,
                expectedCapture: ("text.title", "Diff Viewer")
            )
        case .markdownInline:
            Sample(
                source: "Use `tree-sitter` with *emphasis* and **strong** text.",
                expectedCapture: ("text.literal", "`tree-sitter`")
            )
        case .starlark:
            Sample(
                source: """
                load("@rules_cc//cc:cc_library.bzl", "cc_library")

                def declare_grammar(name):
                    cc_library(name = name, srcs = ["parser.c"])
                """,
                expectedCapture: ("keyword", "def")
            )
        case .proto:
            Sample(
                source: """
                // Greeting service
                syntax = "proto3";

                service Greeter {
                    rpc Greet(GreetRequest) returns (stream GreetReply);
                }
                """,
                expectedCapture: ("keyword", "service")
            )
        }
    }

    func testEveryGrammarLoadsChecksABICompilesQueryAndHighlightsSample() throws {
        let supportedRange = TreeSitterRuntime.compatibleABIVersionRange
        XCTAssertLessThanOrEqual(supportedRange.lowerBound, supportedRange.upperBound)

        for language in HighlightLanguage.allCases {
            let abi = language.abiVersion
            XCTAssertTrue(
                supportedRange.contains(abi),
                "\(language.rawValue) ABI \(abi) outside supported runtime range \(supportedRange)"
            )

            let parser = Parser()
            try parser.setLanguage(language.treeSitterLanguage)

            let config = try language.makeLanguageConfiguration()
            let query = try XCTUnwrap(
                config.queries[.highlights],
                "Missing compiled highlight query for \(language.rawValue)"
            )

            if language == .markdown {
                XCTAssertNotNil(
                    config.queries[.injections],
                    "Markdown grammar should compile its embedded injections query"
                )
            }

            let sample = Self.sample(for: language)
            let tree = try XCTUnwrap(
                parser.parse(sample.source),
                "Parser returned nil tree for \(language.rawValue)"
            )
            let root = try XCTUnwrap(
                tree.rootNode,
                "Tree has no root node for \(language.rawValue)"
            )
            XCTAssertFalse(
                root.hasError,
                "Sample failed to parse cleanly for \(language.rawValue)"
            )

            let cursor = query.execute(node: root, in: tree)
            let nsSource = sample.source as NSString
            let textProvider: SwiftTreeSitter.Predicate.TextProvider = { range, _ in
                guard range.location != NSNotFound,
                      NSMaxRange(range) <= nsSource.length
                else {
                    return nil
                }
                return nsSource.substring(with: range)
            }
            let resolved = cursor.resolve(with: .init(textProvider: textProvider))

            var captures: [(name: String, text: String)] = []
            for capture in resolved.highlights() {
                guard capture.range.location != NSNotFound,
                      NSMaxRange(capture.range) <= nsSource.length
                else {
                    continue
                }
                captures.append((capture.name, nsSource.substring(with: capture.range)))
            }

            XCTAssertFalse(
                captures.isEmpty,
                "Expected highlight captures for \(language.rawValue)"
            )
            XCTAssertTrue(
                captures.contains {
                    $0.name.hasPrefix(sample.expectedCapture.namePrefix)
                        && $0.text == sample.expectedCapture.text
                },
                "Expected capture (\(sample.expectedCapture.namePrefix), \(sample.expectedCapture.text)) for \(language.rawValue), got: \(captures)"
            )
        }
    }

    func testJavaScriptParsesWithTSXGrammarAndHighlights() throws {
        let source = """
        const greeting = "hello";
        function render(name) {
            return <div title={greeting}>{name}</div>;
        }
        """
        let parser = Parser()
        try parser.setLanguage(HighlightLanguage.tsx.treeSitterLanguage)
        let tree = try XCTUnwrap(parser.parse(source))
        let root = try XCTUnwrap(tree.rootNode)
        XCTAssertFalse(root.hasError)

        let query = try HighlightLanguage.tsx.compileHighlightQuery()
        let cursor = query.execute(node: root, in: tree)
        let nsSource = source as NSString
        let resolved = cursor.resolve(with: .init(textProvider: { range, _ in
            guard range.location != NSNotFound, NSMaxRange(range) <= nsSource.length else {
                return nil
            }
            return nsSource.substring(with: range)
        }))

        let captures = resolved.highlights().compactMap { capture -> (String, String)? in
            guard capture.range.location != NSNotFound,
                  NSMaxRange(capture.range) <= nsSource.length
            else {
                return nil
            }
            return (capture.name, nsSource.substring(with: capture.range))
        }

        XCTAssertTrue(captures.contains { $0.0 == "keyword" && $0.1 == "const" })
        XCTAssertTrue(captures.contains { $0.0 == "tag" && $0.1 == "div" })
        XCTAssertTrue(captures.contains { $0.0 == "string" && $0.1 == "\"hello\"" })
    }

    func testTypeScriptCombinedQueryCoversJavaScriptAndTypeScriptConstructs() throws {
        let source = """
        interface User {
            readonly id: number;
            name: string;
        }

        export function greet(user: User): string {
            return "hello";
        }
        """
        let parser = Parser()
        try parser.setLanguage(HighlightLanguage.typeScript.treeSitterLanguage)
        let tree = try XCTUnwrap(parser.parse(source))
        let root = try XCTUnwrap(tree.rootNode)
        XCTAssertFalse(root.hasError)

        let query = try HighlightLanguage.typeScript.compileHighlightQuery()
        let cursor = query.execute(node: root, in: tree)
        let nsSource = source as NSString
        let resolved = cursor.resolve(with: .init(textProvider: { range, _ in
            guard range.location != NSNotFound, NSMaxRange(range) <= nsSource.length else {
                return nil
            }
            return nsSource.substring(with: range)
        }))

        let captures = resolved.highlights().compactMap { capture -> (String, String)? in
            guard capture.range.location != NSNotFound,
                  NSMaxRange(capture.range) <= nsSource.length
            else {
                return nil
            }
            return (capture.name, nsSource.substring(with: capture.range))
        }

        // TypeScript-specific rules
        XCTAssertTrue(captures.contains { $0.0 == "keyword" && $0.1 == "interface" })
        XCTAssertTrue(captures.contains { $0.0 == "type" && $0.1 == "User" })
        XCTAssertTrue(captures.contains { $0.0 == "type.builtin" && $0.1 == "number" })
        XCTAssertTrue(captures.contains { $0.0 == "variable.parameter" && $0.1 == "user" })
        // JavaScript-inherited rules
        XCTAssertTrue(captures.contains { $0.0 == "function" && $0.1 == "greet" })
        XCTAssertTrue(captures.contains { $0.0 == "string" && $0.1 == "\"hello\"" })
    }

    func testMarkdownInjectionsQueryIdentifiesFencedCodeAndInlineContent() throws {
        let source = """
        # Title

        Use `code` here.

        ```rust
        fn main() {}
        ```
        """
        let parser = Parser()
        try parser.setLanguage(HighlightLanguage.markdown.treeSitterLanguage)
        let tree = try XCTUnwrap(parser.parse(source))
        let root = try XCTUnwrap(tree.rootNode)
        XCTAssertFalse(root.hasError)

        let query = try XCTUnwrap(try HighlightLanguage.markdown.compileInjectionsQuery())
        let cursor = query.execute(node: root, in: tree)
        let nsSource = source as NSString

        var capturedByName: [String: [String]] = [:]
        for match in cursor {
            for capture in match.captures {
                guard let name = capture.name,
                      capture.range.location != NSNotFound,
                      NSMaxRange(capture.range) <= nsSource.length
                else {
                    continue
                }
                capturedByName[name, default: []].append(nsSource.substring(with: capture.range))
            }
        }

        XCTAssertTrue(capturedByName["injection.language", default: []].contains("rust"))
        XCTAssertTrue(
            capturedByName["injection.content", default: []].contains { $0.contains("fn main()") }
        )
        XCTAssertTrue(
            capturedByName["injection.content", default: []].contains { $0.contains("Use `code` here.") }
        )
    }

    func testUpstreamLicensesAreEmbeddedAndNonEmpty() {
        let licenses = TreeSitterRuntime.licenses
        XCTAssertGreaterThanOrEqual(licenses.count, HighlightLanguage.allCases.count)

        let components = Set(licenses.map(\.component))
        XCTAssertEqual(components.count, licenses.count, "Duplicate licence entries")

        for license in licenses {
            XCTAssertFalse(
                license.component.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                "Licence entry missing component name"
            )
            XCTAssertFalse(
                license.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                "Licence text empty for \(license.component)"
            )
            XCTAssertTrue(
                license.text.localizedCaseInsensitiveContains("copyright")
                    || license.text.localizedCaseInsensitiveContains("permission"),
                "Unexpected licence body for \(license.component)"
            )
        }

        // Runtime, Swift wrapper, and the separate JavaScript query archive are not
        // 1:1 with HighlightLanguage cases; verify their notices are bundled too.
        XCTAssertTrue(components.contains("tree-sitter"))
        XCTAssertTrue(components.contains("tree-sitter-unicode"))
        XCTAssertTrue(components.contains("swift-tree-sitter"))
        XCTAssertTrue(components.contains("tree-sitter-javascript"))
    }
}
