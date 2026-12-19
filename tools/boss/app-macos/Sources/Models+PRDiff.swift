import Foundation

struct PRDiffSnapshot: Decodable, Equatable, Sendable {
    let prUrl: String
    let baseSha: String
    let headSha: String
    let fetchedAt: String
    let files: [PRDiffFile]

    static func decode(_ value: Any) throws -> Self {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Self.self, from: JSONSerialization.data(withJSONObject: value))
    }
}

struct PRDiffFile: Decodable, Hashable, Identifiable, Sendable {
    let path: String
    let additions: UInt64
    let deletions: UInt64
    let status: String
    let omissionReason: String?
    let patch: String?
    let previousPath: String?
    var id: String { path }

    var placeholder: String {
        switch omissionReason {
        case "binary": "Binary file — no text diff."
        case "oversized": "Diff too large to display. Open on GitHub to inspect this file."
        case "incomplete": "GitHub returned an incomplete patch. Open on GitHub to inspect this file."
        default: "No text patch available (binary, empty file, rename or mode change)."
        }
    }
}

/// Stable value used by SwiftUI's window group and the reader lookup.
enum PRDiffIdentity {
    static func canonicalURL(_ url: String) -> String {
        guard let pr = parseGitHubPRURL(url) else { return url }
        let number = UInt64(pr.number).map(String.init) ?? pr.number
        return "https://github.com/\(pr.org.lowercased())/\(pr.repo.lowercased())/pull/\(number)"
    }
}
