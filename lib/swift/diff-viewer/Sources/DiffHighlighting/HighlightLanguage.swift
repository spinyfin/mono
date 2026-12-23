import Foundation
import SwiftTreeSitter
import TreeSitterMarkdown
import TreeSitterMarkdownInline
import TreeSitterProto
import TreeSitterPython
import TreeSitterRust
import TreeSitterStarlark
import TreeSitterSwift
import TreeSitterTSX
import TreeSitterTypeScript
import TreeSitterYAML

/// Tree-sitter grammars bundled with `DiffHighlighting`.
///
/// JavaScript files are parsed with ``tsx`` because TSX is a superset that
/// also covers JSX and shares the combined JavaScript + TypeScript query.
public enum HighlightLanguage: String, CaseIterable, Hashable, Sendable {
    case rust
    case swift
    case typeScript = "typescript"
    case tsx
    case python
    case yaml
    case markdown
    case markdownInline = "markdown_inline"
    case starlark
    case proto

    /// Compiled tree-sitter language table for this grammar.
    public var treeSitterLanguage: Language {
        switch self {
        case .rust:
            Language(language: tree_sitter_rust())
        case .swift:
            Language(language: tree_sitter_swift())
        case .typeScript:
            Language(language: tree_sitter_typescript())
        case .tsx:
            Language(language: tree_sitter_tsx())
        case .python:
            Language(language: tree_sitter_python())
        case .yaml:
            Language(language: tree_sitter_yaml())
        case .markdown:
            Language(language: tree_sitter_markdown())
        case .markdownInline:
            Language(language: tree_sitter_markdown_inline())
        case .starlark:
            Language(language: tree_sitter_starlark())
        case .proto:
            Language(language: tree_sitter_proto())
        }
    }

    /// Grammar ABI version reported by the compiled parser table.
    public var abiVersion: Int {
        treeSitterLanguage.ABIVersion
    }

    /// Embedded highlight query (`.scm` source) compiled into the binary.
    public var highlightQuerySource: String {
        switch self {
        case .rust:
            EmbeddedTreeSitterData.rustHighlights
        case .swift:
            EmbeddedTreeSitterData.swiftHighlights
        case .typeScript:
            EmbeddedTreeSitterData.typescriptHighlights
        case .tsx:
            EmbeddedTreeSitterData.tsxHighlights
        case .python:
            EmbeddedTreeSitterData.pythonHighlights
        case .yaml:
            EmbeddedTreeSitterData.yamlHighlights
        case .markdown:
            EmbeddedTreeSitterData.markdownHighlights
        case .markdownInline:
            EmbeddedTreeSitterData.markdownInlineHighlights
        case .starlark:
            EmbeddedTreeSitterData.starlarkHighlights
        case .proto:
            EmbeddedTreeSitterData.protoHighlights
        }
    }

    /// Embedded injection query (`.scm` source) when the grammar delegates ranges
    /// to nested grammars (for example Markdown inline text and fenced code blocks).
    public var injectionsQuerySource: String? {
        switch self {
        case .markdown:
            EmbeddedTreeSitterData.markdownInjections
        case .rust, .swift, .typeScript, .tsx, .python, .yaml, .markdownInline, .starlark, .proto:
            nil
        }
    }

    /// Compiles this grammar's embedded highlight query against its language table.
    public func compileHighlightQuery() throws -> Query {
        try Query(language: treeSitterLanguage, data: Data(highlightQuerySource.utf8))
    }

    /// Compiles this grammar's embedded injection query, if it ships one.
    public func compileInjectionsQuery() throws -> Query? {
        guard let source = injectionsQuerySource else {
            return nil
        }
        return try Query(language: treeSitterLanguage, data: Data(source.utf8))
    }

    /// Builds a `SwiftTreeSitter.LanguageConfiguration` using the embedded queries.
    public func makeLanguageConfiguration() throws -> LanguageConfiguration {
        var queries: [Query.Definition: Query] = [
            .highlights: try compileHighlightQuery(),
        ]
        if let injections = try compileInjectionsQuery() {
            queries[.injections] = injections
        }
        return LanguageConfiguration(treeSitterLanguage, name: rawValue, queries: queries)
    }
}
