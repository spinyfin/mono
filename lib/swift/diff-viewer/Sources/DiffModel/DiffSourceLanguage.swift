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
        self.init(name: Self.languageName(forPath: path))
    }

    /// The language name a path implies, including for languages this enum does
    /// not know: `starlark` for `BUILD` and `WORKSPACE`, otherwise the extension.
    public static func languageName(forPath path: String) -> String {
        let path = path as NSString
        let name = path.lastPathComponent
        return name == "BUILD" || name == "WORKSPACE" ? "starlark" : path.pathExtension.lowercased()
    }
}
