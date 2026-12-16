import Foundation

// MARK: - Errors

/// Why an R2 `boss/latest.json` manifest could not be trusted or decoded.
/// Any failure causes discovery to treat R2 as unavailable and fall back to GitHub.
enum ReleaseManifestError: Error, Equatable, CustomStringConvertible {
    case invalidJSON(String)
    case unsupportedSchemaVersion(Int)
    case unsupportedProduct(String)
    case invalidVersion(String)
    case duplicateVersion(String)
    case invalidTag(recorded: String, expected: String)
    case invalidSize(Int)
    case invalidSHA256(String)
    case invalidZipKey(recorded: String, expected: String)
    case invalidSHA256Key(recorded: String, expected: String)
    case unsafeURL(key: String)

    var description: String {
        switch self {
        case .invalidJSON(let detail):
            return "invalid R2 manifest JSON: \(detail)"
        case .unsupportedSchemaVersion(let version):
            return "unsupported R2 manifest schema_version \(version)"
        case .unsupportedProduct(let product):
            return "unsupported R2 manifest product \"\(product)\""
        case .invalidVersion(let version):
            return "invalid R2 manifest release version \"\(version)\""
        case .duplicateVersion(let version):
            return "duplicate R2 manifest release version \"\(version)\""
        case .invalidTag(let recorded, let expected):
            return "invalid R2 manifest tag \"\(recorded)\", expected \"\(expected)\""
        case .invalidSize(let size):
            return "invalid R2 manifest release size \(size)"
        case .invalidSHA256(let sha256):
            return "invalid R2 manifest SHA-256 \"\(sha256)\""
        case .invalidZipKey(let recorded, let expected):
            return "invalid R2 manifest zip_key \"\(recorded)\", expected \"\(expected)\""
        case .invalidSHA256Key(let recorded, let expected):
            return "invalid R2 manifest sha256_key \"\(recorded)\", expected \"\(expected)\""
        case .unsafeURL(let key):
            return "R2 manifest key \"\(key)\" does not resolve under the configured base URL"
        }
    }
}

// MARK: - Validated manifest model

/// A validated Boss release entry parsed from R2 `boss/latest.json`.
struct ReleaseManifestEntry: Equatable, Sendable {
    let version: VersionTuple
    let tag: String
    let commit: String?
    let publishedAt: Date?
    let zipKey: String
    let sha256Key: String
    let zipURL: URL
    let sha256URL: URL
    let size: Int
    let sha256: String
    let notesURL: String?
    let notes: String
}

/// Validated view of `boss/latest.json` from the Cloudflare R2 public release bucket.
///
/// Enforces the invariants published by `tools/release/src/r2/manifest.rs`:
/// - `schema_version == 1` and `product == "boss"` (unknown JSON fields are ignored;
///   higher schema versions fail closed so older apps fall back to GitHub).
/// - Strict `X.Y.Z` version syntax with no leading zeroes and no duplicate versions.
/// - Exact key layout `boss/v<version>/<16-hex>/Boss-<version>.zip` and `.sha256`,
///   joined strictly onto the compiled base URL so a manifest cannot redirect the
///   updater to another host.
struct ReleaseManifest: Equatable, Sendable {
    /// Compiled public R2 origin (matches `[r2].public_url` in `tools/boss/release.toml`).
    static let defaultBaseURL = URL(string: "https://downloads.dubh.dev")!
    static let manifestKey = "boss/latest.json"
    static let supportedSchemaVersion = 1
    static let expectedProduct = "boss"

    let schemaVersion: Int
    let product: String
    let generatedAt: Date?
    let releases: [ReleaseManifestEntry]

    /// URL of `boss/latest.json` under `baseURL`.
    static func manifestURL(baseURL: URL = defaultBaseURL) -> URL {
        resolveKey(manifestKey, baseURL: baseURL) ?? baseURL.appendingPathComponent(manifestKey)
    }

    /// Highest-versioned release in the manifest, or `nil` if `releases` is empty.
    var latestRelease: ReleaseManifestEntry? {
        releases.max(by: { $0.version < $1.version })
    }

    /// Decode and strictly validate `boss/latest.json` bytes, resolving every release's
    /// zip and sidecar URLs against `baseURL`.
    static func parse(_ data: Data, baseURL: URL = defaultBaseURL) throws -> ReleaseManifest {
        let raw: RawManifest
        do {
            raw = try JSONDecoder().decode(RawManifest.self, from: data)
        } catch {
            throw ReleaseManifestError.invalidJSON(error.localizedDescription)
        }

        guard raw.schemaVersion == supportedSchemaVersion else {
            throw ReleaseManifestError.unsupportedSchemaVersion(raw.schemaVersion)
        }
        guard raw.product == expectedProduct else {
            throw ReleaseManifestError.unsupportedProduct(raw.product)
        }

        var seenVersions: Set<String> = []
        var entries: [ReleaseManifestEntry] = []
        entries.reserveCapacity(raw.releases.count)

        for item in raw.releases {
            guard let version = parseStrictVersion(item.version) else {
                throw ReleaseManifestError.invalidVersion(item.version)
            }
            guard seenVersions.insert(item.version).inserted else {
                throw ReleaseManifestError.duplicateVersion(item.version)
            }
            let expectedTag = "boss-v\(item.version)"
            guard item.tag == expectedTag else {
                throw ReleaseManifestError.invalidTag(recorded: item.tag, expected: expectedTag)
            }
            guard item.size > 0 else {
                throw ReleaseManifestError.invalidSize(item.size)
            }
            guard isValidLowercaseSHA256(item.sha256) else {
                throw ReleaseManifestError.invalidSHA256(item.sha256)
            }
            let expectedZipKey = "boss/v\(item.version)/\(item.sha256.prefix(16))/Boss-\(item.version).zip"
            guard item.zipKey == expectedZipKey else {
                throw ReleaseManifestError.invalidZipKey(recorded: item.zipKey, expected: expectedZipKey)
            }
            let expectedSHA256Key = "\(expectedZipKey).sha256"
            guard item.sha256Key == expectedSHA256Key else {
                throw ReleaseManifestError.invalidSHA256Key(recorded: item.sha256Key, expected: expectedSHA256Key)
            }
            guard let zipURL = resolveKey(item.zipKey, baseURL: baseURL) else {
                throw ReleaseManifestError.unsafeURL(key: item.zipKey)
            }
            guard let sha256URL = resolveKey(item.sha256Key, baseURL: baseURL) else {
                throw ReleaseManifestError.unsafeURL(key: item.sha256Key)
            }

            entries.append(ReleaseManifestEntry(
                version: version,
                tag: item.tag,
                commit: item.commit,
                publishedAt: item.publishedAt.flatMap(parseISO8601Date),
                zipKey: item.zipKey,
                sha256Key: item.sha256Key,
                zipURL: zipURL,
                sha256URL: sha256URL,
                size: item.size,
                sha256: item.sha256,
                notesURL: item.notesURL,
                notes: item.notes ?? ""
            ))
        }

        return ReleaseManifest(
            schemaVersion: raw.schemaVersion,
            product: raw.product,
            generatedAt: raw.generatedAt.flatMap(parseISO8601Date),
            releases: entries
        )
    }

    // MARK: - Helpers

    /// Strict 3-part numeric version matching `tools/release/src/r2/manifest.rs`:
    /// each component is non-empty ASCII digits with no leading zeroes (except `"0"`).
    static func parseStrictVersion(_ string: String) -> VersionTuple? {
        let parts = string.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3 else { return nil }
        for part in parts {
            guard !part.isEmpty,
                  part.allSatisfy({ $0.isASCII && $0.isNumber }),
                  part.count == 1 || !part.hasPrefix("0") else {
                return nil
            }
        }
        guard let major = Int(parts[0]),
              let minor = Int(parts[1]),
              let patch = Int(parts[2]) else {
            return nil
        }
        return VersionTuple(major: major, minor: minor, patch: patch)
    }

    static func isValidLowercaseSHA256(_ value: String) -> Bool {
        guard value.count == 64 else { return false }
        return value.utf8.allSatisfy { byte in
            (UInt8(ascii: "0")...UInt8(ascii: "9")).contains(byte)
                || (UInt8(ascii: "a")...UInt8(ascii: "f")).contains(byte)
        }
    }

    /// Join a validated relative object key onto `baseURL` component by component and
    /// confirm scheme, host, and port are unchanged.
    static func resolveKey(_ key: String, baseURL: URL) -> URL? {
        guard !key.isEmpty, !key.hasPrefix("/") else { return nil }
        let components = key.split(separator: "/", omittingEmptySubsequences: false)
        guard !components.isEmpty else { return nil }
        var url = baseURL
        for component in components {
            let segment = String(component)
            guard !segment.isEmpty, segment != ".", segment != ".." else { return nil }
            url.appendPathComponent(segment, isDirectory: false)
        }
        guard url.scheme == baseURL.scheme,
              url.host == baseURL.host,
              url.port == baseURL.port else {
            return nil
        }
        return url
    }

    private static func parseISO8601Date(_ string: String) -> Date? {
        guard !string.isEmpty else { return nil }
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let date = formatter.date(from: string) { return date }
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.date(from: string)
    }
}

// MARK: - Wire JSON types

private struct RawManifest: Decodable {
    let schemaVersion: Int
    let product: String
    let generatedAt: String?
    let releases: [RawRelease]

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case product
        case generatedAt = "generated_at"
        case releases
    }
}

private struct RawRelease: Decodable {
    let version: String
    let tag: String
    let commit: String?
    let publishedAt: String?
    let zipKey: String
    let sha256Key: String
    let size: Int
    let sha256: String
    let notesURL: String?
    let notes: String?

    enum CodingKeys: String, CodingKey {
        case version
        case tag
        case commit
        case publishedAt = "published_at"
        case zipKey = "zip_key"
        case sha256Key = "sha256_key"
        case size
        case sha256
        case notesURL = "notes_url"
        case notes
    }
}
