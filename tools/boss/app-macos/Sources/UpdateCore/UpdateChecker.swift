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
    /// Release publish date sourced from the GitHub API `published_at` field; nil if unavailable.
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
    public let releaseNotes: String
    /// Release notes for every version in (installedVersion, version], newest first.
    /// Always contains at least one entry (for `version` itself) when returned by the checker.
    public let changelog: [ReleaseNote]

    public init(
        tagName: String,
        version: VersionTuple,
        assetURL: URL,
        assetSize: Int,
        releaseNotes: String,
        changelog: [ReleaseNote] = []
    ) {
        self.tagName = tagName
        self.version = version
        self.assetURL = assetURL
        self.assetSize = assetSize
        self.releaseNotes = releaseNotes
        self.changelog = changelog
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

    enum CodingKeys: String, CodingKey {
        case name
        case size
        case browserDownloadURL = "browser_download_url"
    }
}

private let checkerLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "updater")

// MARK: - UpdateChecker actor

/// Polls the unauthenticated GitHub Releases API for newer Boss releases.
///
/// Performs ETag conditional requests to stay within the 60 req/hr unauthenticated
/// rate limit, filters to `boss-v*` tags, skips assetless releases, picks the
/// maximum version tuple, and compares against the running bundle version.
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
    private let fetcher: HTTPFetcher
    private let userAgentVersion: String

    private var storedETag: String?
    private var lastResult: UpdateCheckResult = .upToDate

    static let pageSize = 20

    /// Maximum number of `pageSize`-entry pages to scan when no qualifying `boss-v*`
    /// release appears on earlier pages (5 × 20 = 100 entries, matching the former
    /// single-request window while keeping each individual response small).
    static let maxPages = 5

    /// The page must hold every `boss-v*` release between the running version and the
    /// newest one (the changelog lists them all), and the feed also carries other tools'
    /// releases (about 87 of the last 100 were Boss). A user further behind than the page
    /// reaches gets a truncated changelog, but still the newest release.
    /// 100 full release bodies is ~680 KB and took 10–16 s to build on a cold GitHub
    /// cache, right at the API gateway timeout; 20 is ~140 KB. `releases/latest` can't
    /// be used because it returns the newest release of *any* tool in the repo.
    static let releasesURL = URL(
        string: "https://api.github.com/repos/spinyfin/mono/releases?per_page=\(pageSize)"
    )!

    static func releasesURL(page: Int) -> URL {
        guard page > 1 else { return releasesURL }
        return URL(
            string: "https://api.github.com/repos/spinyfin/mono/releases?per_page=\(pageSize)&page=\(page)"
        )!
    }

    /// Delays before each retry of a transient failure (502/503/504 or a transport
    /// timeout), so each page fetch makes at most `retryBackoff.count + 1` requests.
    /// A cold-cache 504 was observed to be followed by a warm 0.5–1.6 s success, so
    /// two retries cover it.
    ///
    /// Worst-case latency tradeoff: with `requestTimeout = 15` s and `[1, 2]` s
    /// backoff, a single page that times out on every attempt takes up to
    /// `3 × 15 + 1 + 2 = 48` s before surfacing `.networkError`. Fifteen seconds is
    /// generous for a ~140 KB `per_page=20` payload (warm responses complete in
    /// 0.5–1.6 s) while bounding manual-check wait time compared to the default 60 s
    /// URLRequest timeout.
    private let retryBackoff: [TimeInterval]
    private static let requestTimeout: TimeInterval = 15

    // Regex is not Sendable but is immutable after compilation; nonisolated(unsafe)
    // is correct here — we never mutate this value after first use.
    nonisolated(unsafe) private static let bossTagRegex =
        #/^boss-v(?<major>\d+)\.(?<minor>\d+)\.(?<patch>\d+)$/#

    init(
        currentVersionString: String,
        fullVersionString: String,
        fetcher: HTTPFetcher,
        retryBackoff: [TimeInterval] = [1, 2]
    ) {
        self.retryBackoff = retryBackoff
        self.currentVersion = VersionTuple.parse(currentVersionString)
            ?? VersionTuple(major: 0, minor: 0, patch: 0)
        self.isDevBuild = fullVersionString.contains("-dev-")
        self.isUnstampedBuild = fullVersionString.contains("-dev-unstamped")
        self.userAgentVersion = currentVersionString
        self.fetcher = fetcher
    }

    /// Convenience initializer that reads version info from `Bundle.main`.
    static func fromBundle() -> UpdateChecker? {
        guard let info = Bundle.main.infoDictionary,
              let shortVersion = info["CFBundleShortVersionString"] as? String else { return nil }
        let fullVersion = info["BossFullVersion"] as? String ?? shortVersion
        return UpdateChecker(
            currentVersionString: shortVersion,
            fullVersionString: fullVersion,
            fetcher: .live
        )
    }

    func checkForUpdates() async -> UpdateCheckResult {
        if isUnstampedBuild {
            checkerLog.info("update check: unstamped build — reporting up-to-date")
            return .upToDate
        }
        let usingETag = storedETag != nil
        checkerLog.info(
            "update check: current=\(self.currentVersion.description, privacy: .public) url=\(Self.releasesURL.absoluteString, privacy: .public) conditionalRequest=\(usingETag, privacy: .public)"
        )

        var page1ETag: String?
        var accumulatedReleases: [GitHubRelease] = []

        for page in 1...Self.maxPages {
            let request = buildRequest(page: page, etag: page == 1 ? storedETag : nil)
            let data: Data
            let response: HTTPURLResponse
            switch await fetchWithRetry(request) {
            case .response(let d, let r):
                (data, response) = (d, r)
            case .failure(let result):
                return result
            }

            switch response.statusCode {
            case 200:
                if page == 1 {
                    page1ETag = response.value(forHTTPHeaderField: "ETag")
                }
                checkerLog.info("update check: HTTP 200 (page \(page, privacy: .public)) — parsing release feed")
                let pageReleases: [GitHubRelease]
                do {
                    let decoder = JSONDecoder()
                    decoder.dateDecodingStrategy = .iso8601
                    pageReleases = try decoder.decode([GitHubRelease].self, from: data)
                } catch {
                    checkerLog.error("update check: JSON decode failed — \(error.localizedDescription, privacy: .public)")
                    return .networkError("JSON decode failed: \(error.localizedDescription)")
                }

                checkerLog.info(
                    "update check: parsed \(pageReleases.count, privacy: .public) releases from page \(page, privacy: .public)"
                )
                accumulatedReleases.append(contentsOf: pageReleases)

                if let result = evaluateReleases(accumulatedReleases) {
                    if case .networkError = result {
                        return result
                    }
                    if let etag = page1ETag {
                        storedETag = etag
                    }
                    lastResult = result
                    return result
                }

                if pageReleases.count < Self.pageSize {
                    checkerLog.info("update check: no qualifying boss-v* release found (end of feed) — up-to-date")
                    if let etag = page1ETag {
                        storedETag = etag
                    }
                    lastResult = .upToDate
                    return .upToDate
                }

                checkerLog.info(
                    "update check: no qualifying boss-v* release on page \(page, privacy: .public)/\(Self.maxPages, privacy: .public) — fetching next page"
                )

            case 304 where page == 1:
                checkerLog.info("update check: HTTP 304 (cache hit, feed unchanged since last check)")
                return lastResult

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
                return .networkError("HTTP \(response.statusCode)")
            }
        }

        let scannedCount = Self.maxPages * Self.pageSize
        checkerLog.error(
            "update check: no qualifying boss-v* release found in first \(scannedCount, privacy: .public) releases (discovery incomplete)"
        )
        return .networkError("No qualifying boss-v* release found in first \(scannedCount) releases")
    }

    // MARK: - Private helpers

    private enum FetchOutcome {
        case response(Data, HTTPURLResponse)
        case failure(UpdateCheckResult)
    }

    private func buildRequest(page: Int, etag: String?) -> URLRequest {
        var request = URLRequest(url: Self.releasesURL(page: page))
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        request.setValue("2022-11-28", forHTTPHeaderField: "X-GitHub-Api-Version")
        request.setValue("Boss/\(userAgentVersion)", forHTTPHeaderField: "User-Agent")
        if let etag {
            request.setValue(etag, forHTTPHeaderField: "If-None-Match")
        }
        request.timeoutInterval = Self.requestTimeout
        return request
    }

    private func fetchWithRetry(_ request: URLRequest) async -> FetchOutcome {
        var attempt = 0
        while true {
            if Task.isCancelled {
                checkerLog.info("update check: cancelled before attempt \(attempt + 1, privacy: .public)")
                return .failure(.networkError("Cancelled"))
            }
            do {
                let (data, response) = try await fetcher.fetch(request)
                if Self.isTransient(status: response.statusCode), attempt < retryBackoff.count {
                    checkerLog.warning(
                        "update check: HTTP \(response.statusCode, privacy: .public) request-id=\(response.value(forHTTPHeaderField: "x-github-request-id") ?? "none", privacy: .public) — retry \(attempt + 1, privacy: .public)/\(self.retryBackoff.count, privacy: .public)"
                    )
                } else {
                    return .response(data, response)
                }
            } catch let error as URLError where error.code == .timedOut && attempt < retryBackoff.count {
                checkerLog.warning(
                    "update check: timed out — retry \(attempt + 1, privacy: .public)/\(self.retryBackoff.count, privacy: .public)"
                )
            } catch {
                checkerLog.error("update check: network error — \(error.localizedDescription, privacy: .public)")
                return .failure(.networkError(error.localizedDescription))
            }

            do {
                try await Task.sleep(for: .seconds(retryBackoff[attempt]))
            } catch {
                checkerLog.info("update check: cancelled during retry backoff")
                return .failure(.networkError("Cancelled"))
            }
            attempt += 1
        }
    }

    private static func isTransient(status: Int) -> Bool {
        status == 502 || status == 503 || status == 504
    }

    private func evaluateReleases(_ releases: [GitHubRelease]) -> UpdateCheckResult? {
        guard let (latestVersion, release, asset) = selectBestRelease(from: releases) else {
            return nil
        }
        guard latestVersion > currentVersion else {
            checkerLog.info(
                "update check: latest=\(latestVersion.description, privacy: .public) current=\(self.currentVersion.description, privacy: .public) — up-to-date"
            )
            return .upToDate
        }
        guard let assetURL = URL(string: asset.browserDownloadURL) else {
            checkerLog.error("update check: invalid asset URL '\(asset.browserDownloadURL, privacy: .public)'")
            return .networkError("Invalid asset URL: \(asset.browserDownloadURL)")
        }

        let changelog = releaseChangelog(from: releases, above: currentVersion, upTo: latestVersion)
        checkerLog.info(
            "update check: update available — latest=\(latestVersion.description, privacy: .public) current=\(self.currentVersion.description, privacy: .public) tag=\(release.tagName, privacy: .public) assetSize=\(asset.size, privacy: .public) bytes changelogEntries=\(changelog.count, privacy: .public)"
        )
        return .available(AvailableUpdate(
            tagName: release.tagName,
            version: latestVersion,
            assetURL: assetURL,
            assetSize: asset.size,
            releaseNotes: release.body ?? "",
            changelog: changelog
        ))
    }

    /// Returns the highest-versioned `boss-v*` release that has a matching zip asset,
    /// skipping drafts, prereleases, and releases with no downloadable asset.
    private func selectBestRelease(
        from releases: [GitHubRelease]
    ) -> (VersionTuple, GitHubRelease, GitHubAsset)? {
        var best: (VersionTuple, GitHubRelease, GitHubAsset)?

        for release in releases {
            guard !release.draft, !release.prerelease else { continue }

            guard let match = try? Self.bossTagRegex.wholeMatch(in: release.tagName),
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

    /// Returns release notes for all boss-v* versions in `(lowerBound, upperBound]`, sorted
    /// newest-first. Includes releases without downloadable assets — only the download target
    /// requires an asset; intermediate versions without zips still carry meaningful notes.
    private func releaseChangelog(
        from releases: [GitHubRelease],
        above lowerBound: VersionTuple,
        upTo upperBound: VersionTuple
    ) -> [ReleaseNote] {
        var notes: [ReleaseNote] = []
        for release in releases {
            guard !release.draft, !release.prerelease else { continue }
            guard let match = try? Self.bossTagRegex.wholeMatch(in: release.tagName),
                  let major = Int(match.major),
                  let minor = Int(match.minor),
                  let patch = Int(match.patch) else { continue }
            let version = VersionTuple(major: major, minor: minor, patch: patch)
            guard version > lowerBound, version <= upperBound else { continue }
            notes.append(ReleaseNote(version: version, publishedAt: release.publishedAt, notes: release.body ?? ""))
        }
        return notes.sorted { $0.version > $1.version }
    }

    private func parseRateLimitReset(from response: HTTPURLResponse) -> Date {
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
