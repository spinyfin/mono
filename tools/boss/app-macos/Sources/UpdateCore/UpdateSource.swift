import Foundation

// MARK: - Update source identity

/// A distribution source from which Boss releases can be discovered and downloaded.
public enum UpdateSource: String, Codable, CaseIterable, Hashable, Sendable {
    /// Cloudflare R2 public release bucket (`https://downloads.dubh.dev/boss/latest.json`).
    case r2
    /// GitHub Releases API and release assets for `spinyfin/mono`.
    case github
}

/// One downloadable source endpoint for a specific Boss release artifact.
public struct ReleaseSourceAsset: Equatable, Sendable {
    public let source: UpdateSource
    public let assetURL: URL
    /// URL of `<asset>.sha256` on this source, when published.
    public let checksumSidecarURL: URL?
    /// SHA-256 hex digest (64 lowercase ASCII hex digits) independently reported
    /// by this source at discovery time, or `nil` when not resolved at discovery.
    public let sha256: String?

    public init(
        source: UpdateSource,
        assetURL: URL,
        checksumSidecarURL: URL? = nil,
        sha256: String? = nil
    ) {
        self.source = source
        self.assetURL = assetURL
        self.checksumSidecarURL = checksumSidecarURL
        self.sha256 = sha256
    }
}

/// Details recorded when R2 and GitHub both advertise the same version but disagree
/// on its size or SHA-256 (or GitHub has neither a `digest` nor a usable sidecar).
/// In every mismatch case, discovery selects R2 only and never combines the sources.
public struct SourceMismatch: Equatable, Sendable {
    public let version: VersionTuple
    public let r2Size: Int
    public let githubSize: Int
    public let r2SHA256: String
    public let githubSHA256: String?

    public init(
        version: VersionTuple,
        r2Size: Int,
        githubSize: Int,
        r2SHA256: String,
        githubSHA256: String?
    ) {
        self.version = version
        self.r2Size = r2Size
        self.githubSize = githubSize
        self.r2SHA256 = r2SHA256
        self.githubSHA256 = githubSHA256
    }

    /// Key/value summary suitable for `UpdateLog` records.
    var logDetail: [String: String] {
        [
            "version": version.description,
            "r2Size": String(r2Size),
            "githubSize": String(githubSize),
            "r2Sha256": r2SHA256,
            "githubSha256": githubSHA256 ?? "missing",
        ]
    }
}

// MARK: - Per-source kill switches

/// Runtime `UserDefaults` switches controlling which release sources are enabled.
/// Read at every update check so `defaults write` takes effect without a rebuild or
/// restart. Both sources default ON (absent key means `true`).
public enum UpdateSourceSettings {
    public static let r2Key = "boss.update.source.r2"
    public static let githubKey = "boss.update.source.github"

    public static func isR2Enabled(in defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: r2Key) as? Bool ?? true
    }

    public static func isGitHubEnabled(in defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: githubKey) as? Bool ?? true
    }

    public static func enabledSources(in defaults: UserDefaults = .standard) -> Set<UpdateSource> {
        var sources: Set<UpdateSource> = []
        if isR2Enabled(in: defaults) { sources.insert(.r2) }
        if isGitHubEnabled(in: defaults) { sources.insert(.github) }
        return sources
    }
}
