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

    /// Both sides of an oversized or incomplete patch can replace the message.
    var canComputeDiff: Bool {
        omissionReason == "oversized" || omissionReason == "incomplete"
    }

    /// Wire `sides` for `get_pr_file_contents`, or nil when no request is needed.
    var contentsRequestSides: String? {
        if let patch, !patch.isEmpty, omissionReason == nil {
            switch status {
            case "added", "removed", "deleted": return nil
            default: return "old"
            }
        }
        return canComputeDiff ? "both" : nil
    }
}

/// Request body for `get_pr_file_contents`.
struct PRFileContentsQuery: Equatable, Sendable {
    var prUrl: String
    var baseSha: String
    var headSha: String
    var path: String
    var sides: String

    var payload: [String: Any] {
        [
            "type": "get_pr_file_contents",
            "pr_url": prUrl,
            "base_sha": baseSha,
            "head_sha": headSha,
            "path": path,
            "sides": sides,
        ]
    }
}

/// One requested side of `pr_file_contents_result`.
enum PRFileContent: Equatable, Sendable {
    case text(String)
    case missing(reason: String)

    var data: Data? {
        if case .text(let text) = self { return Data(text.utf8) }
        return nil
    }

    static func decode(_ value: Any?) -> Self? {
        guard let object = value as? [String: Any], let type = object["type"] as? String else { return nil }
        switch type {
        case "text":
            guard let text = object["text"] as? String else { return nil }
            return .text(text)
        case "missing":
            guard let reason = object["reason"] as? String else { return nil }
            return .missing(reason: reason)
        default:
            return nil
        }
    }
}

/// Correlated reply to `get_pr_file_contents`.
struct PRFileContents: Equatable, Sendable {
    let prUrl: String
    let baseSha: String
    let headSha: String
    let path: String
    let mergeBaseSha: String?
    let old: PRFileContent?
    let new: PRFileContent?

    static func decode(_ value: Any) throws -> Self {
        guard let object = value as? [String: Any],
              let prUrl = object["pr_url"] as? String,
              let baseSha = object["base_sha"] as? String,
              let headSha = object["head_sha"] as? String,
              let path = object["path"] as? String
        else {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "pr_file_contents missing fields"))
        }
        if let raw = object["old"], PRFileContent.decode(raw) == nil {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "invalid old side"))
        }
        if let raw = object["new"], PRFileContent.decode(raw) == nil {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "invalid new side"))
        }
        return Self(
            prUrl: prUrl, baseSha: baseSha, headSha: headSha, path: path,
            mergeBaseSha: object["merge_base_sha"] as? String,
            old: PRFileContent.decode(object["old"]),
            new: PRFileContent.decode(object["new"])
        )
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
