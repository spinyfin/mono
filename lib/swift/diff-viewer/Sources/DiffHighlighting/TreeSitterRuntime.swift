import SwiftTreeSitter

/// Upstream third-party licence text bundled for redistribution by host applications
/// and command-line tools.
public struct TreeSitterLicense: Sendable, Equatable, Hashable {
    public let component: String
    public let text: String

    public init(component: String, text: String) {
        self.component = component
        self.text = text
    }
}

/// Metadata for the pinned tree-sitter runtime and bundled grammar components.
public enum TreeSitterRuntime: Sendable {
    /// Maximum grammar ABI version accepted by the linked tree-sitter runtime.
    public static var languageVersion: Int {
        Language.version
    }

    /// Minimum grammar ABI version accepted by the linked tree-sitter runtime.
    public static var minimumCompatibleLanguageVersion: Int {
        Language.minimumCompatibleVersion
    }

    /// Inclusive range of grammar ABI versions supported by the linked runtime.
    public static var compatibleABIVersionRange: ClosedRange<Int> {
        minimumCompatibleLanguageVersion...languageVersion
    }

    /// Upstream licence texts for the runtime, Swift wrapper, and every grammar archive.
    public static let licenses: [TreeSitterLicense] = EmbeddedTreeSitterData.licenses.map {
        TreeSitterLicense(component: $0.component, text: $0.text)
    }
}
