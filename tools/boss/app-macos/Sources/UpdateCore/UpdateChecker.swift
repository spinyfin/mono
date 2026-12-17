import Foundation
import os.log

// MARK: - Version types

public struct VersionTuple: Comparable, Equatable, Sendable, CustomStringConvertible {
    public let major: Int
    public let minor: Int
    public let patch: Int

    public init(major: Int, minor: Int, patch: Int) {
        self.major = major
        self.minor = minor
        self.patch = patch
    }

    public var description: String { "\(major).\(minor).\(patch)" }

    public static func parse(_ string: String) -> VersionTuple? {
        let parts = string.split(separator: ".", maxSplits: 2, omittingEmptySubsequences: false)
        guard parts.count == 3,
              let major = Int(parts[0]),
              let minor = Int(parts[1]),
              let patch = Int(parts[2]) else { return nil }
        return VersionTuple(major: major, minor: minor, patch: patch)
    }

    public static func < (lhs: VersionTuple, rhs: VersionTuple) -> Bool {
        if lhs.major != rhs.major { return lhs.major < rhs.major }
        if lhs.minor != rhs.minor { return lhs.minor < rhs.minor }
        return lhs.patch < rhs.patch
    }
}

/// One entry in the per-version changelog shown when multiple releases are available.
public struct ReleaseNote: Equatable, Sendable {
    public let version: VersionTuple
    /// Release publish date sourced from the R2 manifest or GitHub API `published_at` field; nil if unavailable.
    public let publishedAt: Date?
    public let notes: String

    public init(version: VersionTuple, publishedAt: Date?, notes: String) {
        self.version = version
        self.publishedAt = publishedAt
        self.notes = notes
    }
}

public struct AvailableUpdate: Equatable, Sendable {
    /// The update attempt this release belongs to, set by `UpdateModel` at the update
    /// decision (the check that found it) and carried into staging, so every record of
    /// the attempt shares one id. `nil` straight out of the checker.
    public var attemptID: String? = nil
    public let tagName: String
    public let version: VersionTuple
    public let assetURL: URL
    public let assetSize: Int
    /// URL of the release's `<asset>.sha256` sidecar, or `nil` when the release
    /// does not publish one. For GitHub-only updates, the downloader treats `nil` as a
    /// failed update when checksum enforcement is on; it never silently skips verification.
    public let checksumSidecarURL: URL?
    public let releaseNotes: String
    /// Release notes for every version in (installedVersion, version], newest first.
    /// Always contains at least one entry (for `version` itself) when returned by the checker.
    public let changelog: [ReleaseNote]
    /// Downloadable sources authorised to serve this release. Holds both `.r2` and
    /// `.github` only when both independently reported the same version, size, and SHA-256.
    public let sources: [ReleaseSourceAsset]
    /// Expected SHA-256 from the R2 manifest (set for R2-only and matched dual-source
    /// updates; `nil` for GitHub-only updates, which verify against the GitHub sidecar).
    /// When non-nil, verification always enforces this digest directly without touching
    /// GitHub and is never disabled by `boss.update.checksumVerification`.
    public let verificationSHA256: String?
    /// Populated when R2 and GitHub advertised the same version with conflicting size
    /// or SHA-256 (or GitHub had no verifiable digest/sidecar), causing discovery to
    /// select R2 only.
    public let sourceMismatch: SourceMismatch?

    public init(
        tagName: String,
        version: VersionTuple,
        assetURL: URL,
        assetSize: Int,
        checksumSidecarURL: URL? = nil,
        releaseNotes: String,
        changelog: [ReleaseNote] = [],
        sources: [ReleaseSourceAsset]? = nil,
        verificationSHA256: String? = nil,
        sourceMismatch: SourceMismatch? = nil
    ) {
        self.tagName = tagName
        self.version = version
        self.assetURL = assetURL
        self.assetSize = assetSize
        self.checksumSidecarURL = checksumSidecarURL
        self.releaseNotes = releaseNotes
        self.changelog = changelog
        self.sources = sources ?? [
            ReleaseSourceAsset(
                source: .github,
                assetURL: assetURL,
                checksumSidecarURL: checksumSidecarURL,
                sha256: verificationSHA256
            ),
        ]
        self.verificationSHA256 = verificationSHA256
        self.sourceMismatch = sourceMismatch
    }
}

public enum UpdateCheckResult: Equatable, Sendable {
    case upToDate
    case available(AvailableUpdate)
    /// Polling must suspend until `retryAfter`.
    case rateLimited(retryAfter: Date)
    case networkError(String)
}

// MARK: - HTTP abstraction (injectable for tests)

struct HTTPFetcher: Sendable {
    let fetch: @Sendable (URLRequest) async throws -> (Data, HTTPURLResponse)

    static let live = HTTPFetcher { request in
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let httpResponse = response as? HTTPURLResponse else {
            throw URLError(.badServerResponse)
        }
        return (data, httpResponse)
    }

    static let noop = HTTPFetcher { _ in throw URLError(.cancelled) }
}

// MARK: - GitHub API response types

private struct GitHubRelease: Decodable, Sendable {
    let tagName: String
    let draft: Bool
    let prerelease: Bool
    let body: String?
    let publishedAt: Date?
    let assets: [GitHubAsset]

    enum CodingKeys: String, CodingKey {
        case tagName = "tag_name"
        case draft
        case prerelease
        case body
        case publishedAt = "published_at"
        case assets
    }
}

private struct GitHubAsset: Decodable, Sendable {
    let name: String
    let size: Int
    let browserDownloadURL: String
    let digest: String?

    enum CodingKeys: String, CodingKey {
        case name
        case size
        case browserDownloadURL = "browser_download_url"
        case digest
    }
}

private let checkerLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "updater")

// MARK: - UpdateChecker actor

/// Discovers newer Boss releases from both the Cloudflare R2 manifest (`boss/latest.json`)
/// and the unauthenticated GitHub Releases API, offering the highest version from any
/// enabled source.
///
/// Queries enabled sources concurrently; once either returns a usable result, waits at
/// most `secondSourceWait` (5 s) for the other before proceeding. Two sources are authorised
/// to serve the same update only when both independently report equal size and SHA-256
/// (GitHub's API `digest`, falling back to its `.sha256` sidecar). Disagreements select
/// R2 only and log `source_mismatch`.
actor UpdateChecker {

    /// True when `BossFullVersion` in the bundle contains `-dev-`; callers use
    /// this to suppress auto-install while still surfacing update availability.
    nonisolated let isDevBuild: Bool

    /// True when `BossFullVersion` carries the `-dev-unstamped` placeholder.
    /// Unstamped local/CI builds have no tag-derived version to compare against
    /// published releases, so update checks report `.upToDate` instead of
    /// showing a permanent update badge.
    nonisolated let isUnstampedBuild: Bool

    /// The running version the checker compares releases against (internal so
    /// `UpdateModel` can stamp it onto update-log records).
    let currentVersion: VersionTuple
    private let githubFetcher: HTTPFetcher
    private let manifestFetcher: HTTPFetcher
    private let sidecarFetcher: ChecksumSidecarFetcher
    private let r2BaseURL: URL
    private let enabledSources: @Sendable () -> Set<UpdateSource>
    private let secondSourceWait: TimeInterval
    private let userAgentVersion: String
    private let log: UpdateLog?

    private var storedETag: String?
    private var cachedPage1: [GitHubRelease]?
    private var storedR2ETag: String?
    private var cachedR2Manifest: ReleaseManifest?

    /// Entries per response: ~140 KB rather than ~680 KB for 100 full release bodies.
    /// Smaller payloads avoid cold GitHub cache responses approaching gateway timeouts.
    static let pageSize = 20

    /// Upper bound on pages scanned for the maximum qualifying `boss-v*` version.
    /// Five pages span 100 entries, including interleaved checkleft/repobin releases.
    static let maxPages = 5

    /// Maximum time to wait for the slower discovery source after the first source
    /// returns a usable answer.
    static let defaultSecondSourceWait: TimeInterval = 5

    /// The feed carries releases for multiple tools, so `releases/latest` cannot select
    /// the newest Boss version. Changelogs include versions within the scanned window;
    /// users further behind that window receive a truncated changelog.
    static let releasesURL = URL(
        string: "https://api.github.com/repos/spinyfin/mono/releases?per_page=\(pageSize)"
    )!

    static func releasesURL(page: Int) -> URL {
        guard page > 1 else { return releasesURL }
        return URL(
            string: "https://api.github.com/repos/spinyfin/mono/releases?per_page=\(pageSize)&page=\(page)"
        )!
    }

    private let retryBackoff: [TimeInterval]
    private static let requestTimeout: TimeInterval = 15

    // Regex is not Sendable but is immutable after compilation; nonisolated(unsafe)
    // is correct here — we never mutate this value after first use.
    nonisolated(unsafe) private static let bossTagRegex =
        #/^boss-v(?<major>\d+)\.(?<minor>\d+)\.(?<patch>\d+)$/#

    /// Designated dual-source initializer.
    init(
        currentVersionString: String,
        fullVersionString: String,
        githubFetcher: HTTPFetcher,
        manifestFetcher: HTTPFetcher,
        sidecarFetcher: ChecksumSidecarFetcher = .live,
        r2BaseURL: URL = ReleaseManifest.defaultBaseURL,
        enabledSources: @escaping @Sendable () -> Set<UpdateSource> = { [.r2, .github] },
        secondSourceWait: TimeInterval = UpdateChecker.defaultSecondSourceWait,
        retryBackoff: [TimeInterval] = [1, 2],
        log: UpdateLog? = nil
    ) {
        self.retryBackoff = retryBackoff
        self.currentVersion = VersionTuple.parse(currentVersionString)
            ?? VersionTuple(major: 0, minor: 0, patch: 0)
        self.isDevBuild = fullVersionString.contains("-dev-")
        self.isUnstampedBuild = fullVersionString.contains("-dev-unstamped")
        self.userAgentVersion = currentVersionString
        self.githubFetcher = githubFetcher
        self.manifestFetcher = manifestFetcher
        self.sidecarFetcher = sidecarFetcher
        self.r2BaseURL = r2BaseURL
        self.enabledSources = enabledSources
        self.secondSourceWait = secondSourceWait
        self.log = log
    }

    /// Single-source GitHub convenience initializer kept for focused GitHub-only tests.
    init(
        currentVersionString: String,
        fullVersionString: String,
        fetcher: HTTPFetcher,
        retryBackoff: [TimeInterval] = [1, 2]
    ) {
        self.init(
            currentVersionString: currentVersionString,
            fullVersionString: fullVersionString,
            githubFetcher: fetcher,
            manifestFetcher: .noop,
            sidecarFetcher: .live,
            r2BaseURL: ReleaseManifest.defaultBaseURL,
            enabledSources: { [.github] },
            secondSourceWait: UpdateChecker.defaultSecondSourceWait,
            retryBackoff: retryBackoff,
            log: nil
        )
    }

    /// Convenience initializer that reads version info from `Bundle.main` and evaluates
    /// `boss.update.source.r2` / `boss.update.source.github` from `defaults` on each check.
    static func fromBundle(
        defaults: UserDefaults = .standard,
        log: UpdateLog? = nil
    ) -> UpdateChecker? {
        guard let info = Bundle.main.infoDictionary,
              let shortVersion = info["CFBundleShortVersionString"] as? String else { return nil }
        let fullVersion = info["BossFullVersion"] as? String ?? shortVersion
        nonisolated(unsafe) let defaults = defaults
        return UpdateChecker(
            currentVersionString: shortVersion,
            fullVersionString: fullVersion,
            githubFetcher: .live,
            manifestFetcher: .live,
            sidecarFetcher: .live,
            r2BaseURL: ReleaseManifest.defaultBaseURL,
            enabledSources: { UpdateSourceSettings.enabledSources(in: defaults) },
            log: log
        )
    }

    /// Parse GitHub's `assets[].digest` field (`"sha256:<64 hex>"`) into lowercase 64-hex.
    static func parseGitHubSHA256Digest(_ digest: String?) -> String? {
        guard let digest, digest.hasPrefix("sha256:") else { return nil }
        let hex = String(digest.dropFirst("sha256:".count))
        guard hex.count == 64, hex.allSatisfy({ $0.isASCII && $0.isHexDigit }) else { return nil }
        return hex.lowercased()
    }

    func checkForUpdates() async -> UpdateCheckResult {
        if isUnstampedBuild {
            checkerLog.info("update check: unstamped build — reporting up-to-date")
            return .upToDate
        }

        let enabled = enabledSources()
        guard !enabled.isEmpty else {
            let message = "All update sources are turned off"
            checkerLog.warning("update check: \(message, privacy: .public)")
            log?.record(
                stage: "check",
                event: "sources-disabled",
                level: "warning",
                attempt: nil,
                from: currentVersion,
                detail: ["r2": "false", "github": "false"]
            )
            return .networkError(message)
        }

        let r2Enabled = enabled.contains(.r2)
        let githubEnabled = enabled.contains(.github)
        let r2ETagSnapshot = storedR2ETag
        let r2ManifestSnapshot = cachedR2Manifest
        let ghETagSnapshot = storedETag
        let ghPage1Snapshot = cachedPage1

        let (r2Outcome, githubOutcome) = await fetchEnabledSources(
            r2Enabled: r2Enabled,
            githubEnabled: githubEnabled,
            r2ETag: r2ETagSnapshot,
            r2CachedManifest: r2ManifestSnapshot,
            githubETag: ghETagSnapshot,
            githubCachedPage1: ghPage1Snapshot
        )

        if case .success(let manifest, let newETag) = r2Outcome {
            cachedR2Manifest = manifest
            storedR2ETag = newETag
        }
        if case .success(_, let page1, let newETag) = githubOutcome {
            cachedPage1 = page1
            storedETag = newETag
        }

        return await resolveCheckResult(
            r2Enabled: r2Enabled,
            githubEnabled: githubEnabled,
            r2Outcome: r2Outcome,
            githubOutcome: githubOutcome
        )
    }

    // MARK: - Concurrent source fetching

    private enum R2FetchOutcome: Sendable {
        case success(ReleaseManifest, etag: String?)
        case failure(String)

        var hasUsableReleases: Bool {
            if case .success(let manifest, _) = self {
                return !manifest.releases.isEmpty
            }
            return false
        }
    }

    private enum GitHubFetchOutcome: Sendable {
        case success(releases: [GitHubRelease], page1: [GitHubRelease]?, etag: String?)
        case rateLimited(retryAfter: Date)
        case failure(String)

        var isUsable: Bool {
            if case .success = self { return true }
            return false
        }
    }

    private enum RaceEvent: Sendable {
        case r2(R2FetchOutcome)
        case github(GitHubFetchOutcome)
        case graceExpired
    }

    private func fetchEnabledSources(
        r2Enabled: Bool,
        githubEnabled: Bool,
        r2ETag: String?,
        r2CachedManifest: ReleaseManifest?,
        githubETag: String?,
        githubCachedPage1: [GitHubRelease]?
    ) async -> (R2FetchOutcome?, GitHubFetchOutcome?) {
        let userAgent = userAgentVersion
        let backoff = retryBackoff
        let ghFetcher = githubFetcher
        let r2Fetcher = manifestFetcher
        let baseURL = r2BaseURL
        let current = currentVersion

        if r2Enabled && !githubEnabled {
            let r2 = await Self.fetchR2(
                baseURL: baseURL,
                userAgentVersion: userAgent,
                storedETag: r2ETag,
                cachedManifest: r2CachedManifest,
                fetcher: r2Fetcher,
                retryBackoff: backoff
            )
            return (r2, nil)
        }

        if githubEnabled && !r2Enabled {
            let gh = await Self.fetchGitHub(
                currentVersion: current,
                userAgentVersion: userAgent,
                storedETag: githubETag,
                cachedPage1: githubCachedPage1,
                fetcher: ghFetcher,
                retryBackoff: backoff
            )
            return (nil, gh)
        }

        // Both sources enabled: query concurrently; once one yields a usable answer,
        // wait at most `secondSourceWait` for the other before proceeding.
        let grace = secondSourceWait
        return await withTaskGroup(of: RaceEvent.self) { group in
            group.addTask {
                .r2(await Self.fetchR2(
                    baseURL: baseURL,
                    userAgentVersion: userAgent,
                    storedETag: r2ETag,
                    cachedManifest: r2CachedManifest,
                    fetcher: r2Fetcher,
                    retryBackoff: backoff
                ))
            }
            group.addTask {
                .github(await Self.fetchGitHub(
                    currentVersion: current,
                    userAgentVersion: userAgent,
                    storedETag: githubETag,
                    cachedPage1: githubCachedPage1,
                    fetcher: ghFetcher,
                    retryBackoff: backoff
                ))
            }

            var r2Outcome: R2FetchOutcome?
            var githubOutcome: GitHubFetchOutcome?
            var graceStarted = false

            while let event = await group.next() {
                switch event {
                case .r2(let outcome):
                    r2Outcome = outcome
                    if githubOutcome != nil {
                        group.cancelAll()
                        return (r2Outcome, githubOutcome)
                    }
                    if outcome.hasUsableReleases, !graceStarted {
                        graceStarted = true
                        group.addTask {
                            try? await Task.sleep(for: .seconds(grace))
                            return .graceExpired
                        }
                    }
                case .github(let outcome):
                    githubOutcome = outcome
                    if r2Outcome != nil {
                        group.cancelAll()
                        return (r2Outcome, githubOutcome)
                    }
                    if outcome.isUsable, !graceStarted {
                        graceStarted = true
                        group.addTask {
                            try? await Task.sleep(for: .seconds(grace))
                            return .graceExpired
                        }
                    }
                case .graceExpired:
                    checkerLog.info(
                        "update check: second source did not respond within \(grace, privacy: .public)s — proceeding with available source"
                    )
                    group.cancelAll()
                    return (r2Outcome, githubOutcome)
                }
            }
            return (r2Outcome, githubOutcome)
        }
    }

    // MARK: - R2 manifest fetch

    private static func fetchR2(
        baseURL: URL,
        userAgentVersion: String,
        storedETag: String?,
        cachedManifest: ReleaseManifest?,
        fetcher: HTTPFetcher,
        retryBackoff: [TimeInterval]
    ) async -> R2FetchOutcome {
        let url = ReleaseManifest.manifestURL(baseURL: baseURL)
        var request = URLRequest(url: url)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.setValue("Boss/\(userAgentVersion)", forHTTPHeaderField: "User-Agent")
        if let storedETag {
            request.setValue(storedETag, forHTTPHeaderField: "If-None-Match")
        }
        request.timeoutInterval = requestTimeout

        checkerLog.info(
            "update check (r2): url=\(url.absoluteString, privacy: .public) conditionalRequest=\(storedETag != nil, privacy: .public)"
        )

        let data: Data
        let response: HTTPURLResponse
        switch await fetchWithRetry(request, fetcher: fetcher, retryBackoff: retryBackoff, sourceLabel: "r2") {
        case .response(let d, let r):
            (data, response) = (d, r)
        case .failure(let message):
            return .failure("R2: \(message)")
        }

        switch response.statusCode {
        case 200:
            do {
                let manifest = try ReleaseManifest.parse(data, baseURL: baseURL)
                let newETag = response.value(forHTTPHeaderField: "ETag")
                checkerLog.info(
                    "update check (r2): HTTP 200 — parsed \(manifest.releases.count, privacy: .public) releases"
                )
                return .success(manifest, etag: newETag)
            } catch {
                checkerLog.warning(
                    "update check (r2): invalid manifest — \(String(describing: error), privacy: .public)"
                )
                return .failure("R2: \(error)")
            }

        case 304:
            guard let cachedManifest else {
                return .failure("R2: HTTP 304 without cached manifest")
            }
            checkerLog.info("update check (r2): HTTP 304 — reusing cached manifest")
            return .success(cachedManifest, etag: storedETag)

        default:
            checkerLog.warning("update check (r2): HTTP \(response.statusCode, privacy: .public)")
            return .failure("R2: HTTP \(response.statusCode)")
        }
    }

    // MARK: - GitHub releases fetch

    private static func fetchGitHub(
        currentVersion: VersionTuple,
        userAgentVersion: String,
        storedETag: String?,
        cachedPage1: [GitHubRelease]?,
        fetcher: HTTPFetcher,
        retryBackoff: [TimeInterval]
    ) async -> GitHubFetchOutcome {
        let usingETag = storedETag != nil
        checkerLog.info(
            "update check: current=\(currentVersion.description, privacy: .public) url=\(releasesURL.absoluteString, privacy: .public) conditionalRequest=\(usingETag, privacy: .public)"
        )

        var accumulatedReleases: [GitHubRelease] = []
        var latestPage1 = cachedPage1
        var latestETag = storedETag

        for page in 1...maxPages {
            let request = buildGitHubRequest(
                page: page,
                etag: page == 1 ? storedETag : nil,
                userAgentVersion: userAgentVersion
            )
            let data: Data
            let response: HTTPURLResponse
            switch await fetchWithRetry(request, fetcher: fetcher, retryBackoff: retryBackoff, sourceLabel: "github") {
            case .response(let d, let r):
                (data, response) = (d, r)
            case .failure(let message):
                return .failure(message)
            }

            let pageReleases: [GitHubRelease]
            switch response.statusCode {
            case 200:
                checkerLog.info("update check: HTTP 200 (page \(page, privacy: .public)) — parsing release feed")
                do {
                    let decoder = JSONDecoder()
                    decoder.dateDecodingStrategy = .iso8601
                    pageReleases = try decoder.decode([GitHubRelease].self, from: data)
                } catch {
                    checkerLog.error("update check: JSON decode failed — \(error.localizedDescription, privacy: .public)")
                    return .failure("JSON decode failed: \(error.localizedDescription)")
                }

                checkerLog.info(
                    "update check: parsed \(pageReleases.count, privacy: .public) releases from page \(page, privacy: .public)"
                )
                if page == 1 {
                    latestPage1 = pageReleases
                    latestETag = response.value(forHTTPHeaderField: "ETag")
                }

            case 304 where page == 1:
                guard let cachedPage1 else {
                    return .failure("HTTP 304 without cached releases")
                }
                checkerLog.info("update check: HTTP 304 — reusing page 1; later pages require revalidation")
                pageReleases = cachedPage1

            case 403, 429:
                let retryAfter = parseRateLimitReset(from: response)
                checkerLog.warning(
                    "update check: rate limited (HTTP \(response.statusCode, privacy: .public)) request-id=\(response.value(forHTTPHeaderField: "x-github-request-id") ?? "none", privacy: .public) — retry after \(retryAfter.description, privacy: .public)"
                )
                return .rateLimited(retryAfter: retryAfter)

            default:
                checkerLog.error(
                    "update check: unexpected HTTP \(response.statusCode, privacy: .public) request-id=\(response.value(forHTTPHeaderField: "x-github-request-id") ?? "none", privacy: .public)"
                )
                return .failure("HTTP \(response.statusCode)")
            }

            accumulatedReleases.append(contentsOf: pageReleases)
            if pageReleases.count < pageSize {
                return .success(releases: accumulatedReleases, page1: latestPage1, etag: latestETag)
            }
            // Publish date ordering cannot establish the maximum version on an earlier page.
            checkerLog.info("update check: scanned full page \(page, privacy: .public)/\(maxPages, privacy: .public)")
        }

        if selectBestGitHubRelease(from: accumulatedReleases) != nil {
            return .success(releases: accumulatedReleases, page1: latestPage1, etag: latestETag)
        }
        let scannedCount = maxPages * pageSize
        checkerLog.error(
            "update check: no qualifying boss-v* release found in first \(scannedCount, privacy: .public) releases (discovery incomplete)"
        )
        return .failure("No qualifying boss-v* release found in first \(scannedCount) releases")
    }

    // MARK: - Result resolution and disagreement rules

    private func resolveCheckResult(
        r2Enabled: Bool,
        githubEnabled: Bool,
        r2Outcome: R2FetchOutcome?,
        githubOutcome: GitHubFetchOutcome?
    ) async -> UpdateCheckResult {
        let manifest: ReleaseManifest?
        let r2Error: String?
        switch r2Outcome {
        case .success(let parsed, _):
            manifest = parsed
            r2Error = nil
        case .failure(let message):
            manifest = nil
            r2Error = message
        case nil:
            manifest = nil
            r2Error = r2Enabled ? "R2 timed out waiting for response" : nil
        }

        let ghReleases: [GitHubRelease]?
        let ghRateLimited: Date?
        let ghError: String?
        switch githubOutcome {
        case .success(let releases, _, _):
            ghReleases = releases
            ghRateLimited = nil
            ghError = nil
        case .rateLimited(let retryAfter):
            ghReleases = nil
            ghRateLimited = retryAfter
            ghError = "GitHub rate limited"
        case .failure(let message):
            ghReleases = nil
            ghRateLimited = nil
            ghError = message
        case nil:
            ghReleases = nil
            ghRateLimited = nil
            ghError = githubEnabled ? "GitHub timed out waiting for response" : nil
        }

        let r2Best = manifest?.latestRelease
        let ghBest = ghReleases.flatMap { Self.selectBestGitHubRelease(from: $0) }

        // If neither source succeeded, surface the failure.
        let r2SucceededWithData = manifest != nil && !(manifest!.releases.isEmpty && githubEnabled && ghReleases == nil)
        let ghSucceeded = ghReleases != nil

        if !r2SucceededWithData && !ghSucceeded {
            // Preserve rate-limit backoff when GitHub is the only active signal (either
            // GitHub-only mode or R2 has an empty manifest with no releases yet).
            if let retryAfter = ghRateLimited, (!r2Enabled || (manifest != nil && manifest!.releases.isEmpty)) {
                return .rateLimited(retryAfter: retryAfter)
            }
            if let ghError, let r2Error, r2Enabled, githubEnabled {
                return .networkError("\(r2Error); GitHub: \(ghError)")
            }
            if let ghError { return .networkError(ghError) }
            if let r2Error { return .networkError(r2Error) }
            return .networkError("Update check failed")
        }

        // Determine the highest version offered by any enabled, succeeding source.
        let highestVersion: VersionTuple
        switch (r2Best?.version, ghBest?.0) {
        case let (r2V?, ghV?):
            highestVersion = max(r2V, ghV)
        case let (r2V?, nil):
            highestVersion = r2V
        case let (nil, ghV?):
            highestVersion = ghV
        case (nil, nil):
            checkerLog.info("update check: no qualifying releases available — up-to-date")
            return .upToDate
        }

        guard highestVersion > currentVersion else {
            checkerLog.info(
                "update check: latest=\(highestVersion.description, privacy: .public) current=\(self.currentVersion.description, privacy: .public) — up-to-date"
            )
            return .upToDate
        }

        let changelog = Self.mergeChangelog(
            manifest: manifest,
            githubReleases: ghReleases,
            above: currentVersion,
            upTo: highestVersion
        )

        // Decide which source(s) serve `highestVersion`.
        let r2Candidate = r2Best.flatMap { $0.version == highestVersion ? $0 : nil }
        let ghCandidate = ghBest.flatMap { $0.0 == highestVersion ? $0 : nil }

        switch (r2Candidate, ghCandidate) {
        case let (r2?, gh?):
            return await resolveSameVersion(r2: r2, github: gh, changelog: changelog)

        case let (r2?, nil):
            return makeR2OnlyResult(r2: r2, changelog: changelog, mismatch: nil)

        case let (nil, gh?):
            return makeGitHubOnlyResult(github: gh, changelog: changelog)

        case (nil, nil):
            return .upToDate
        }
    }

    private func resolveSameVersion(
        r2: ReleaseManifestEntry,
        github: (VersionTuple, GitHubRelease, GitHubAsset),
        changelog: [ReleaseNote]
    ) async -> UpdateCheckResult {
        let (_, ghRelease, ghAsset) = github
        let ghSidecarURL = Self.sidecarURL(for: ghAsset, in: ghRelease)
        let ghAssetURL = URL(string: ghAsset.browserDownloadURL)

        // Resolve GitHub's independent SHA-256: API `digest` first, falling back to
        // GitHub's `.sha256` sidecar only when `digest` is missing and sizes match.
        let ghSHA256: String?
        if let rawDigest = ghAsset.digest, !rawDigest.isEmpty {
            ghSHA256 = Self.parseGitHubSHA256Digest(rawDigest)
        } else if ghAsset.size == r2.size, let ghSidecarURL {
            ghSHA256 = await fetchGitHubSidecarDigest(url: ghSidecarURL, assetName: ghAsset.name)
        } else {
            ghSHA256 = nil
        }

        if let ghAssetURL,
           ghAsset.size == r2.size,
           let ghSHA256,
           ghSHA256 == r2.sha256
        {
            let r2Source = ReleaseSourceAsset(
                source: .r2,
                assetURL: r2.zipURL,
                checksumSidecarURL: r2.sha256URL,
                sha256: r2.sha256
            )
            let ghSource = ReleaseSourceAsset(
                source: .github,
                assetURL: ghAssetURL,
                checksumSidecarURL: ghSidecarURL,
                sha256: ghSHA256
            )
            checkerLog.info(
                "update check: update available (sources=r2,github) — latest=\(r2.version.description, privacy: .public) current=\(self.currentVersion.description, privacy: .public) tag=\(r2.tag, privacy: .public) assetSize=\(r2.size, privacy: .public) bytes sha256=\(r2.sha256, privacy: .public) changelogEntries=\(changelog.count, privacy: .public)"
            )
            return .available(AvailableUpdate(
                tagName: r2.tag,
                version: r2.version,
                assetURL: r2.zipURL,
                assetSize: r2.size,
                checksumSidecarURL: ghSidecarURL ?? r2.sha256URL,
                releaseNotes: r2.notes,
                changelog: changelog,
                sources: [r2Source, ghSource],
                verificationSHA256: r2.sha256,
                sourceMismatch: nil
            ))
        }

        // Disagreement (or missing/unusable GitHub digest & sidecar): R2 only, never combine.
        let mismatch = SourceMismatch(
            version: r2.version,
            r2Size: r2.size,
            githubSize: ghAsset.size,
            r2SHA256: r2.sha256,
            githubSHA256: ghSHA256
        )
        checkerLog.warning(
            "update check: source_mismatch for \(r2.version.description, privacy: .public) — r2(size=\(r2.size, privacy: .public), sha256=\(r2.sha256, privacy: .public)) vs github(size=\(ghAsset.size, privacy: .public), sha256=\(ghSHA256 ?? "missing", privacy: .public)); selecting R2 only"
        )
        log?.record(
            stage: "check",
            event: "source_mismatch",
            level: "warning",
            attempt: nil,
            from: currentVersion,
            to: r2.version,
            detail: mismatch.logDetail
        )
        return makeR2OnlyResult(r2: r2, changelog: changelog, mismatch: mismatch)
    }

    private func makeR2OnlyResult(
        r2: ReleaseManifestEntry,
        changelog: [ReleaseNote],
        mismatch: SourceMismatch?
    ) -> UpdateCheckResult {
        let r2Source = ReleaseSourceAsset(
            source: .r2,
            assetURL: r2.zipURL,
            checksumSidecarURL: r2.sha256URL,
            sha256: r2.sha256
        )
        checkerLog.info(
            "update check: update available (sources=r2) — latest=\(r2.version.description, privacy: .public) current=\(self.currentVersion.description, privacy: .public) tag=\(r2.tag, privacy: .public) assetSize=\(r2.size, privacy: .public) bytes sha256=\(r2.sha256, privacy: .public) changelogEntries=\(changelog.count, privacy: .public)"
        )
        return .available(AvailableUpdate(
            tagName: r2.tag,
            version: r2.version,
            assetURL: r2.zipURL,
            assetSize: r2.size,
            checksumSidecarURL: r2.sha256URL,
            releaseNotes: r2.notes,
            changelog: changelog,
            sources: [r2Source],
            verificationSHA256: r2.sha256,
            sourceMismatch: mismatch
        ))
    }

    private func makeGitHubOnlyResult(
        github: (VersionTuple, GitHubRelease, GitHubAsset),
        changelog: [ReleaseNote]
    ) -> UpdateCheckResult {
        let (latestVersion, release, asset) = github
        guard let assetURL = URL(string: asset.browserDownloadURL) else {
            checkerLog.error("update check: invalid asset URL '\(asset.browserDownloadURL, privacy: .public)'")
            return .networkError("Invalid asset URL: \(asset.browserDownloadURL)")
        }
        let checksumSidecarURL = Self.sidecarURL(for: asset, in: release)
        if checksumSidecarURL == nil {
            checkerLog.warning(
                "update check: release \(release.tagName, privacy: .public) has no \(asset.name, privacy: .public).sha256 asset — the update will fail checksum verification"
            )
        }
        let apiDigest = Self.parseGitHubSHA256Digest(asset.digest)
        let ghSource = ReleaseSourceAsset(
            source: .github,
            assetURL: assetURL,
            checksumSidecarURL: checksumSidecarURL,
            sha256: apiDigest
        )
        checkerLog.info(
            "update check: update available (sources=github) — latest=\(latestVersion.description, privacy: .public) current=\(self.currentVersion.description, privacy: .public) tag=\(release.tagName, privacy: .public) assetSize=\(asset.size, privacy: .public) bytes checksumSidecar=\(checksumSidecarURL?.absoluteString ?? "missing", privacy: .public) changelogEntries=\(changelog.count, privacy: .public)"
        )
        return .available(AvailableUpdate(
            tagName: release.tagName,
            version: latestVersion,
            assetURL: assetURL,
            assetSize: asset.size,
            checksumSidecarURL: checksumSidecarURL,
            releaseNotes: release.body ?? "",
            changelog: changelog,
            sources: [ghSource],
            verificationSHA256: nil,
            sourceMismatch: nil
        ))
    }

    private func fetchGitHubSidecarDigest(url: URL, assetName: String) async -> String? {
        let fetcher = sidecarFetcher
        let timeout = secondSourceWait
        enum SidecarRace: Sendable {
            case fetched(Result<Data, any Error>)
            case timedOut
        }
        let fetched: Data? = await withTaskGroup(of: SidecarRace.self) { group in
            group.addTask {
                do {
                    return .fetched(.success(try await fetcher.fetch(url)))
                } catch {
                    return .fetched(.failure(error))
                }
            }
            group.addTask {
                try? await Task.sleep(for: .seconds(timeout))
                return .timedOut
            }
            defer { group.cancelAll() }
            guard let first = await group.next() else { return nil }
            switch first {
            case .fetched(.success(let data)):
                return data
            case .fetched(.failure(let error)):
                checkerLog.warning(
                    "update check: GitHub sidecar fallback failed for \(assetName, privacy: .public) — \(String(describing: error), privacy: .public)"
                )
                return nil
            case .timedOut:
                checkerLog.warning(
                    "update check: GitHub sidecar fallback timed out after \(timeout, privacy: .public)s for \(assetName, privacy: .public)"
                )
                return nil
            }
        }
        guard let data = fetched else { return nil }
        do {
            return try ChecksumSidecar.parse(data, expectedAssetName: assetName)
        } catch {
            checkerLog.warning(
                "update check: GitHub sidecar fallback unparseable for \(assetName, privacy: .public) — \(String(describing: error), privacy: .public)"
            )
            return nil
        }
    }

    // MARK: - Private helpers

    private enum FetchOutcome {
        case response(Data, HTTPURLResponse)
        case failure(String)
    }

    private static func buildGitHubRequest(
        page: Int,
        etag: String?,
        userAgentVersion: String
    ) -> URLRequest {
        var request = URLRequest(url: releasesURL(page: page))
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        request.setValue("2022-11-28", forHTTPHeaderField: "X-GitHub-Api-Version")
        request.setValue("Boss/\(userAgentVersion)", forHTTPHeaderField: "User-Agent")
        if let etag {
            request.setValue(etag, forHTTPHeaderField: "If-None-Match")
        }
        request.timeoutInterval = requestTimeout
        return request
    }

    private static func fetchWithRetry(
        _ request: URLRequest,
        fetcher: HTTPFetcher,
        retryBackoff: [TimeInterval],
        sourceLabel: String
    ) async -> FetchOutcome {
        var attempt = 0
        while true {
            if Task.isCancelled {
                checkerLog.info("update check (\(sourceLabel, privacy: .public)): cancelled before attempt \(attempt + 1, privacy: .public)")
                return .failure("Cancelled")
            }
            do {
                let (data, response) = try await fetcher.fetch(request)
                if isTransient(status: response.statusCode), attempt < retryBackoff.count {
                    checkerLog.warning(
                        "update check (\(sourceLabel, privacy: .public)): HTTP \(response.statusCode, privacy: .public) request-id=\(response.value(forHTTPHeaderField: "x-github-request-id") ?? "none", privacy: .public) — retry \(attempt + 1, privacy: .public)/\(retryBackoff.count, privacy: .public)"
                    )
                } else {
                    return .response(data, response)
                }
            } catch let error as URLError where error.code == .timedOut && attempt < retryBackoff.count {
                checkerLog.warning(
                    "update check (\(sourceLabel, privacy: .public)): timed out — retry \(attempt + 1, privacy: .public)/\(retryBackoff.count, privacy: .public)"
                )
            } catch is CancellationError {
                checkerLog.info("update check (\(sourceLabel, privacy: .public)): cancelled")
                return .failure("Cancelled")
            } catch let error as URLError where error.code == .cancelled {
                checkerLog.info("update check (\(sourceLabel, privacy: .public)): cancelled")
                return .failure("Cancelled")
            } catch {
                checkerLog.error("update check (\(sourceLabel, privacy: .public)): network error — \(error.localizedDescription, privacy: .public)")
                return .failure(error.localizedDescription)
            }

            do {
                try await Task.sleep(for: .seconds(retryBackoff[attempt]))
            } catch {
                checkerLog.info("update check (\(sourceLabel, privacy: .public)): cancelled during retry backoff")
                return .failure("Cancelled")
            }
            attempt += 1
        }
    }

    private static func isTransient(status: Int) -> Bool {
        status == 502 || status == 503 || status == 504
    }

    private static func sidecarURL(for asset: GitHubAsset, in release: GitHubRelease) -> URL? {
        let sidecarName = "\(asset.name).sha256"
        guard let sidecar = release.assets.first(where: { $0.name == sidecarName }) else {
            return nil
        }
        guard let url = URL(string: sidecar.browserDownloadURL) else {
            checkerLog.error(
                "update check: invalid checksum sidecar URL '\(sidecar.browserDownloadURL, privacy: .public)'"
            )
            return nil
        }
        return url
    }

    /// Returns the highest-versioned `boss-v*` release that has a matching zip asset,
    /// skipping drafts, prereleases, and releases with no downloadable asset.
    private static func selectBestGitHubRelease(
        from releases: [GitHubRelease]
    ) -> (VersionTuple, GitHubRelease, GitHubAsset)? {
        var best: (VersionTuple, GitHubRelease, GitHubAsset)?

        for release in releases {
            guard !release.draft, !release.prerelease else { continue }

            guard let match = try? bossTagRegex.wholeMatch(in: release.tagName),
                  let major = Int(match.major),
                  let minor = Int(match.minor),
                  let patch = Int(match.patch) else { continue }

            let version = VersionTuple(major: major, minor: minor, patch: patch)
            let expectedAsset = "Boss-\(major).\(minor).\(patch).zip"
            guard let asset = release.assets.first(where: { $0.name == expectedAsset }) else {
                continue
            }

            if best == nil || version > best!.0 {
                best = (version, release, asset)
            }
        }

        return best
    }

    /// Builds release notes for all versions in `(lowerBound, upperBound]`, sorted
    /// newest-first. Manifest entries take precedence; GitHub release bodies fill in
    /// versions not covered by the manifest (for example, releases older than R2's
    /// retention window, or a GitHub-only release).
    private static func mergeChangelog(
        manifest: ReleaseManifest?,
        githubReleases: [GitHubRelease]?,
        above lowerBound: VersionTuple,
        upTo upperBound: VersionTuple
    ) -> [ReleaseNote] {
        var byVersion: [String: ReleaseNote] = [:]

        if let manifest {
            for entry in manifest.releases {
                guard entry.version > lowerBound, entry.version <= upperBound else { continue }
                byVersion[entry.version.description] = ReleaseNote(
                    version: entry.version,
                    publishedAt: entry.publishedAt,
                    notes: entry.notes
                )
            }
        }

        if let githubReleases {
            for release in githubReleases {
                guard !release.draft, !release.prerelease else { continue }
                guard let match = try? bossTagRegex.wholeMatch(in: release.tagName),
                      let major = Int(match.major),
                      let minor = Int(match.minor),
                      let patch = Int(match.patch) else { continue }
                let version = VersionTuple(major: major, minor: minor, patch: patch)
                guard version > lowerBound, version <= upperBound else { continue }
                if byVersion[version.description] == nil {
                    byVersion[version.description] = ReleaseNote(
                        version: version,
                        publishedAt: release.publishedAt,
                        notes: release.body ?? ""
                    )
                }
            }
        }

        return byVersion.values.sorted { $0.version > $1.version }
    }

    private static func parseRateLimitReset(from response: HTTPURLResponse) -> Date {
        // Prefer Retry-After (seconds or HTTP-date) over X-RateLimit-Reset (epoch).
        if let retryAfter = response.value(forHTTPHeaderField: "Retry-After"),
           let seconds = TimeInterval(retryAfter) {
            return Date(timeIntervalSinceNow: seconds)
        }
        if let reset = response.value(forHTTPHeaderField: "X-RateLimit-Reset"),
           let epoch = TimeInterval(reset) {
            return Date(timeIntervalSince1970: epoch)
        }
        return Date(timeIntervalSinceNow: 3600)
    }
}
