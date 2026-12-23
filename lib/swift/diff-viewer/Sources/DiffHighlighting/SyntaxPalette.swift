import DiffModel

extension SyntaxColor {
    static func capture(_ name: String, nodeType: String?) -> SyntaxColor? {
        // Rust's query groups numeric and boolean literals under
        // constant.builtin; keep numeric colours consistent across grammars.
        if name == "constant.builtin", nodeType == "integer_literal" || nodeType == "float_literal" {
            return .number
        }
        let parts = name.split(separator: ".")
        switch parts.first {
        case "none": return .plain
        case "comment": return .comment
        case "keyword", "conditional", "repeat", "include", "exception": return .keyword
        case "string", "character": return .string
        case "number", "float": return .number
        case "type", "constructor": return .type
        case "function", "method": return .function
        case "variable", "parameter": return .variable
        case "constant", "boolean": return .constant
        case "property", "field", "attribute": return .property
        case "punctuation": return .punctuation
        case "operator": return .operatorSymbol
        case "tag": return .tag
        case "text", "markup":
            switch parts.dropFirst().first {
            case "title", "heading": return .heading
            case "literal", "raw": return .string
            case "emphasis", "italic": return .emphasis
            case "strong", "bold": return .strong
            case "uri", "reference", "link": return .link
            default: return nil
            }
        default: return nil
        }
    }
}

extension HighlightLanguage {
    /// Common file/fence language names. Unknown names have no grammar fallback.
    public init?(name: String) {
        switch name.lowercased().trimmingCharacters(in: .whitespacesAndNewlines) {
        case "rust", "rs": self = .rust
        case "swift": self = .swift
        case "typescript", "ts": self = .typeScript
        case "tsx", "javascript", "js", "jsx": self = .tsx
        case "python", "py": self = .python
        case "yaml", "yml": self = .yaml
        case "markdown", "md": self = .markdown
        case "markdown_inline": self = .markdownInline
        case "starlark", "bzl", "bazel": self = .starlark
        case "proto": self = .proto
        default: return nil
        }
    }
}
