import Foundation

/// Shared language names for parser selection and wrapping controls.
public enum DiffSourceLanguage: String, Sendable {
    case rust, swift, typescript, tsx, python, yaml, markdown, markdownInline = "markdown_inline", starlark, proto

    public init?(name: String) {
        switch name.lowercased().trimmingCharacters(in: .whitespacesAndNewlines) {
        case "rust", "rs": self = .rust
        case "swift": self = .swift
        case "typescript", "ts", "mts", "cts": self = .typescript
        case "tsx", "javascript", "js", "jsx", "mjs", "cjs": self = .tsx
        case "python", "py", "pyi": self = .python
        case "yaml", "yml": self = .yaml
        case "markdown", "md": self = .markdown
        case "markdown_inline": self = .markdownInline
        case "starlark", "bzl", "bazel", "star": self = .starlark
        case "proto": self = .proto
        default: return nil
        }
    }

    public init?(path: String) {
        let url = URL(fileURLWithPath: path)
        let name = url.lastPathComponent
        self.init(name: name == "BUILD" || name == "WORKSPACE" ? "starlark" : url.pathExtension)
    }
}
