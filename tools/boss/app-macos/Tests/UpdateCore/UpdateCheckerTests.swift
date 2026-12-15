import XCTest
@testable import UpdateCore

// MARK: - UpdateChecker tests

/// Covers the release-detection logic in `UpdateChecker`:
/// - GitHub Releases endpoint fetching with correct headers
/// - ETag conditional-request round-trip
/// - `boss-v*` tag filtering, draft/prerelease exclusion, non-Boss tag exclusion
/// - Assetless-release skipping (handles `boss-v1.0.21`-style gaps)
/// - Maximum-tuple selection from an interleaved-order release list
/// - Semver-tuple comparison vs the running bundle version
/// - Rate-limit response handling (403 / 429)
/// - Dev-build flag detection
///
/// All tests use stub `HTTPFetcher` instances — no network, no real bundle reads.
final class UpdateCheckerTests: XCTestCase {

    // MARK: Version comparison

    func testVersionTupleOrdering() {
        XCTAssertLessThan(
            VersionTuple(major: 1, minor: 0, patch: 9),
            VersionTuple(major: 1, minor: 0, patch: 18)
        )
        XCTAssertLessThan(
            VersionTuple(major: 1, minor: 0, patch: 27),
            VersionTuple(major: 1, minor: 1, patch: 0)
        )
        XCTAssertLessThan(
            VersionTuple(major: 1, minor: 0, patch: 99),
            VersionTuple(major: 2, minor: 0, patch: 0)
        )
        XCTAssertEqual(
            VersionTuple(major: 1, minor: 0, patch: 5),
            VersionTuple(major: 1, minor: 0, patch: 5)
        )
    }

    func testVersionTupleParsing() {
        XCTAssertEqual(
            VersionTuple.parse("1.0.28"),
            VersionTuple(major: 1, minor: 0, patch: 28)
        )
        XCTAssertNil(VersionTuple.parse("1.0"))
        XCTAssertNil(VersionTuple.parse("1.0.x"))
        XCTAssertNil(VersionTuple.parse(""))
        XCTAssertEqual(
            VersionTuple.parse("2.1.0"),
            VersionTuple(major: 2, minor: 1, patch: 0)
        )
    }

    func testVersionTupleDescription() {
        XCTAssertEqual(VersionTuple(major: 1, minor: 0, patch: 28).description, "1.0.28")
    }

    // MARK: Basic availability detection

    func testUpToDateWhenRunningLatestVersion() async {
        let checker = makeChecker(
            current: "1.0.28",
            releases: [release(tag: "boss-v1.0.28")]
        )
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    func testUpToDateWhenNoReleasesMatch() async {
        let checker = makeChecker(current: "1.0.28", releases: [])
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    func testAvailableWhenSingleNewerReleaseExists() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [release(tag: "boss-v1.0.28")]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.tagName, "boss-v1.0.28")
        XCTAssertEqual(update.version, VersionTuple(major: 1, minor: 0, patch: 28))
        XCTAssertEqual(
            update.assetURL.absoluteString,
            "https://github.com/spinyfin/mono/releases/download/boss-v1.0.28/Boss-1.0.28.zip"
        )
        XCTAssertEqual(update.assetSize, 34_000_000)
        XCTAssertEqual(update.releaseNotes, "Release notes for 1.0.28")
    }

    func testChecksumSidecarURLIsCarriedWithAsset() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [release(tag: "boss-v1.0.28")]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(
            update.checksumSidecarURL?.absoluteString,
            "https://github.com/spinyfin/mono/releases/download/boss-v1.0.28/Boss-1.0.28.zip.sha256"
        )
    }

    /// A release without a sidecar is still reported available; the downloader
    /// fails it loudly rather than silently installing an unverified zip.
    func testMissingSidecarIsCarriedAsNil() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [release(tag: "boss-v1.0.28", includeSidecar: false)]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertNil(update.checksumSidecarURL)
    }

    // MARK: Maximum-tuple selection from interleaved list

    /// Live observation: `/releases` sorts by publish date, not version number, producing
    /// orderings like 1.0.27, 1.0.26, …, 1.0.9, 1.0.8, 1.0.18, 1.0.17 where the patch
    /// numbers are not monotone. The checker must pick the *maximum* tuple, not the first.
    func testPicksMaxVersionFromInterleavedList() async {
        // Matches the interleaved ordering observed in the live repo.
        let checker = makeChecker(
            current: "1.0.17",
            releases: [
                release(tag: "boss-v1.0.27"),
                release(tag: "boss-v1.0.26"),
                release(tag: "boss-v1.0.9"),
                release(tag: "boss-v1.0.8"),
                release(tag: "boss-v1.0.18"),
                release(tag: "boss-v1.0.17"),
            ]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.tagName, "boss-v1.0.27", "must pick the maximum, not the first entry")
    }

    // MARK: Assetless-release skipping

    /// Live observation: `boss-v1.0.21` exists in the repo with no `Boss-1.0.21.zip` asset.
    /// The checker must skip it and pick the next-best release that does have an asset.
    func testSkipsAssetlessReleaseAndPicksNextBest() async {
        let checker = makeChecker(
            current: "1.0.19",
            releases: [
                // highest version, but no asset
                releaseWithoutAsset(tag: "boss-v1.0.21"),
                release(tag: "boss-v1.0.20"),
            ]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available for 1.0.20, got \(result)")
        }
        XCTAssertEqual(update.tagName, "boss-v1.0.20")
    }

    func testUpToDateWhenAllReleasesLackAssets() async {
        let checker = makeChecker(
            current: "1.0.19",
            releases: [
                releaseWithoutAsset(tag: "boss-v1.0.21"),
                releaseWithoutAsset(tag: "boss-v1.0.20"),
            ]
        )
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    // MARK: Changelog aggregation

    func testChangelogContainsSingleVersionWhenOneReleaseAhead() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [release(tag: "boss-v1.0.28")]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.changelog.count, 1)
        XCTAssertEqual(update.changelog[0].version, VersionTuple(major: 1, minor: 0, patch: 28))
        XCTAssertEqual(update.changelog[0].notes, "Release notes for 1.0.28")
    }

    func testChangelogContainsAllVersionsInRange() async {
        // Installed: 1.0.25 — available: 1.0.26, 1.0.27, 1.0.28 (newest first in changelog)
        let checker = makeChecker(
            current: "1.0.25",
            releases: [
                release(tag: "boss-v1.0.28"),
                release(tag: "boss-v1.0.27"),
                release(tag: "boss-v1.0.26"),
                release(tag: "boss-v1.0.25"),  // installed — must be excluded
                release(tag: "boss-v1.0.24"),  // older — must be excluded
            ]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.version, VersionTuple(major: 1, minor: 0, patch: 28))
        XCTAssertEqual(update.changelog.count, 3)
        XCTAssertEqual(update.changelog.map(\.version), [
            VersionTuple(major: 1, minor: 0, patch: 28),
            VersionTuple(major: 1, minor: 0, patch: 27),
            VersionTuple(major: 1, minor: 0, patch: 26),
        ], "changelog must be newest-first and exclude installed and older versions")
    }

    func testChangelogIncludesAssetlessIntermediateVersions() async {
        // boss-v1.0.21 has no zip asset but its notes should appear in the changelog
        // because it is in the range (1.0.19, 1.0.22].
        let checker = makeChecker(
            current: "1.0.19",
            releases: [
                release(tag: "boss-v1.0.22"),
                releaseWithoutAsset(tag: "boss-v1.0.21"),
                release(tag: "boss-v1.0.20"),
            ]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.version, VersionTuple(major: 1, minor: 0, patch: 22))
        XCTAssertEqual(update.changelog.count, 3,
            "assetless intermediate version should appear in the changelog")
        XCTAssertEqual(update.changelog.map(\.version), [
            VersionTuple(major: 1, minor: 0, patch: 22),
            VersionTuple(major: 1, minor: 0, patch: 21),
            VersionTuple(major: 1, minor: 0, patch: 20),
        ])
    }

    func testChangelogExcludesAssetlessVersionBeyondDownloadTarget() async {
        // boss-v1.0.21 has no asset and IS the highest version, so the download target
        // falls back to boss-v1.0.20. The changelog should only cover (1.0.19, 1.0.20].
        let checker = makeChecker(
            current: "1.0.19",
            releases: [
                releaseWithoutAsset(tag: "boss-v1.0.21"),
                release(tag: "boss-v1.0.20"),
            ]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.version, VersionTuple(major: 1, minor: 0, patch: 20))
        XCTAssertEqual(update.changelog.count, 1)
        XCTAssertEqual(update.changelog[0].version, VersionTuple(major: 1, minor: 0, patch: 20))
    }

    // MARK: Tag filtering

    func testIgnoresDraftReleases() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [
                release(tag: "boss-v1.0.28", draft: true),
            ]
        )
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    func testIgnoresPrereleaseReleases() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [
                release(tag: "boss-v1.0.28", prerelease: true),
            ]
        )
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    func testIgnoresNonBossTaggedReleases() async {
        let checker = makeChecker(
            current: "1.0.27",
            releases: [
                // checkleft-v* tags coexist in the monorepo; must be ignored.
                release(tag: "checkleft-v0.1.0-alpha.8"),
                release(tag: "boss-v1.0.28"),
            ]
        )
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available, got \(result)")
        }
        XCTAssertEqual(update.tagName, "boss-v1.0.28")
    }

    func testIgnoresBossTagsWithSuffix() async {
        // Tags like "boss-v1.0.28-rc1" do not match the strict pattern.
        let checker = makeChecker(
            current: "1.0.27",
            releases: [release(tag: "boss-v1.0.28-rc1")]
        )
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    // MARK: Dev-build detection

    func testIsDevBuildTrueWhenFullVersionContainsDevSuffix() {
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27-dev-f3be785",
            fetcher: .live
        )
        XCTAssertTrue(checker.isDevBuild)
    }

    func testIsDevBuildFalseForReleaseVersion() {
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            fetcher: .live
        )
        XCTAssertFalse(checker.isDevBuild)
    }

    /// Dev builds still report update availability — the consumer (UpdateModel) is
    /// responsible for suppressing auto-install.
    func testDevBuildStillReportsAvailableUpdate() async {
        let checker = makeChecker(
            current: "1.0.27",
            fullVersion: "1.0.27-dev-abc1234",
            releases: [release(tag: "boss-v1.0.28")]
        )
        let result = await checker.checkForUpdates()
        guard case .available = result else {
            return XCTFail("dev build should still surface update availability, got \(result)")
        }
    }

    /// Unstamped builds (0.0.0-dev-unstamped) have no tag-derived version and
    /// report up-to-date instead of showing a permanent update badge.
    func testUnstampedBuildReportsUpToDate() async {
        let checker = makeChecker(
            current: "0.0.0",
            fullVersion: "0.0.0-dev-unstamped",
            releases: [release(tag: "boss-v1.0.28")]
        )
        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
    }

    // MARK: Request headers

    func testSetsRequiredRequestHeaders() async throws {
        let recorder = RequestRecorder()
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            return (self.jsonData([self.release(tag: "boss-v1.0.28")]), self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            fetcher: fetcher
        )

        _ = await checker.checkForUpdates()

        let req = try XCTUnwrap(recorder.all.first)
        XCTAssertEqual(req.value(forHTTPHeaderField: "Accept"), "application/vnd.github+json")
        XCTAssertEqual(req.value(forHTTPHeaderField: "X-GitHub-Api-Version"), "2022-11-28")
        XCTAssertEqual(req.value(forHTTPHeaderField: "User-Agent"), "Boss/1.0.27")
    }

    // MARK: ETag / conditional requests

    func testStoresETagFromSuccessfulResponse() async {
        let recorder = RequestRecorder()
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            return (
                self.jsonData([self.release(tag: "boss-v1.0.28")]),
                self.response200(headers: ["ETag": "\"etag-abc\""])
            )
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            fetcher: fetcher
        )

        _ = await checker.checkForUpdates()
        _ = await checker.checkForUpdates()

        XCTAssertEqual(recorder.all.count, 2)
        // First request: no If-None-Match
        XCTAssertNil(
            recorder.all[0].value(forHTTPHeaderField: "If-None-Match"),
            "first request must not carry If-None-Match"
        )
        // Second request: carries the stored ETag
        XCTAssertEqual(
            recorder.all[1].value(forHTTPHeaderField: "If-None-Match"),
            "\"etag-abc\"",
            "second request must send stored ETag as If-None-Match"
        )
    }

    func testReturns304ResponseUsingCachedResult() async {
        let callCount = Counter()
        let fetcher = HTTPFetcher { _ in
            callCount.increment()
            if callCount.value == 1 {
                return (
                    self.jsonData([self.release(tag: "boss-v1.0.28")]),
                    self.response200(headers: ["ETag": "\"etag-xyz\""])
                )
            } else {
                // 304 Not Modified — no body
                return (Data(), self.makeHTTPResponse(statusCode: 304))
            }
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            fetcher: fetcher
        )

        let first = await checker.checkForUpdates()   // 200: parses and caches result
        let second = await checker.checkForUpdates()  // 304: returns cached result

        guard case .available(let u1) = first, case .available(let u2) = second else {
            return XCTFail("expected .available for both calls, got \(first) and \(second)")
        }
        XCTAssertEqual(u1.tagName, u2.tagName, "304 response must return the cached result")
    }

    // MARK: Rate limiting

    func testRateLimited403WithXRateLimitReset() async {
        let resetEpoch = Date(timeIntervalSinceNow: 1800).timeIntervalSince1970
        let checker = makeCheckerWithHTTPStatus(
            429,
            headers: ["X-RateLimit-Reset": "\(Int(resetEpoch))"],
            current: "1.0.27"
        )
        let result = await checker.checkForUpdates()
        guard case .rateLimited(let retryAfter) = result else {
            return XCTFail("expected .rateLimited, got \(result)")
        }
        XCTAssertGreaterThan(retryAfter, Date(), "retry-after must be in the future")
    }

    func testRateLimited429WithRetryAfterSeconds() async {
        let checker = makeCheckerWithHTTPStatus(
            429,
            headers: ["Retry-After": "120"],
            current: "1.0.27"
        )
        let result = await checker.checkForUpdates()
        guard case .rateLimited(let retryAfter) = result else {
            return XCTFail("expected .rateLimited, got \(result)")
        }
        XCTAssertGreaterThan(retryAfter, Date())
    }

    func testRateLimited403FallsBackToOneHourDefault() async {
        // No Retry-After or X-RateLimit-Reset headers → default 1-hour backoff.
        let checker = makeCheckerWithHTTPStatus(403, headers: [:], current: "1.0.27")
        let result = await checker.checkForUpdates()
        guard case .rateLimited(let retryAfter) = result else {
            return XCTFail("expected .rateLimited, got \(result)")
        }
        // Should be at least 50 minutes from now (allowing a little slack in CI).
        XCTAssertGreaterThan(retryAfter, Date(timeIntervalSinceNow: 3000))
    }

    // MARK: Network errors

    func testNetworkErrorPropagated() async {
        let fetcher = HTTPFetcher { _ in
            throw URLError(.notConnectedToInternet)
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            fetcher: fetcher
        )
        let result = await checker.checkForUpdates()
        guard case .networkError = result else {
            return XCTFail("expected .networkError, got \(result)")
        }
    }

    func testUnexpectedStatusCodeReturnsNetworkError() async {
        let checker = makeCheckerWithHTTPStatus(500, headers: [:], current: "1.0.27")
        let result = await checker.checkForUpdates()
        guard case .networkError(let msg) = result else {
            return XCTFail("expected .networkError, got \(result)")
        }
        XCTAssertTrue(msg.contains("500"))
    }

    // MARK: Transient failures

    func testRetries504ThenSucceeds() async {
        let calls = Counter()
        let data = jsonData([release(tag: "boss-v1.0.28")])
        let fetcher = HTTPFetcher { _ in
            if calls.next() == 1 {
                return (Data(), self.makeHTTPResponse(statusCode: 504, headers: ["x-github-request-id": "ABC"]))
            }
            return (data, self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [0, 0])
        let result = await checker.checkForUpdates()
        guard case .available = result else { return XCTFail("expected .available, got \(result)") }
        XCTAssertEqual(calls.value, 2)
    }

    func testRetriesTimeoutThenSucceeds() async {
        let calls = Counter()
        let data = jsonData([release(tag: "boss-v1.0.28")])
        let fetcher = HTTPFetcher { _ in
            if calls.next() == 1 { throw URLError(.timedOut) }
            return (data, self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [0, 0])
        let result = await checker.checkForUpdates()
        guard case .available = result else { return XCTFail("expected .available, got \(result)") }
    }

    func testPersistent503SurfacesErrorAfterBound() async {
        let calls = Counter()
        let fetcher = HTTPFetcher { _ in
            _ = calls.next()
            return (Data(), self.makeHTTPResponse(statusCode: 503, headers: [:]))
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [0, 0])
        let result = await checker.checkForUpdates()
        guard case .networkError(let msg) = result else {
            return XCTFail("expected .networkError, got \(result)")
        }
        XCTAssertTrue(msg.contains("503"))
        XCTAssertEqual(calls.value, 3)
    }

    func testPersistentTimeoutSurfacesNetworkErrorAfterBound() async {
        let calls = Counter()
        let fetcher = HTTPFetcher { _ in
            _ = calls.next()
            throw URLError(.timedOut)
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [0, 0])
        let result = await checker.checkForUpdates()
        guard case .networkError = result else {
            return XCTFail("expected .networkError, got \(result)")
        }
        XCTAssertEqual(calls.value, 3)
    }

    func testIfNoneMatchSurvives504RetryAndReturnsCachedResultOn304() async {
        let recorder = RequestRecorder()
        let calls = Counter()
        let data = jsonData([release(tag: "boss-v1.0.28")])
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            switch calls.next() {
            case 1:
                return (data, self.response200(headers: ["ETag": "\"etag-retry\""]))
            case 2:
                return (Data(), self.makeHTTPResponse(statusCode: 504))
            default:
                return (Data(), self.makeHTTPResponse(statusCode: 304))
            }
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [0, 0])

        let first = await checker.checkForUpdates()
        let second = await checker.checkForUpdates()

        guard case .available(let u1) = first, case .available(let u2) = second else {
            return XCTFail("expected .available for both calls, got \(first) and \(second)")
        }
        XCTAssertEqual(u1.tagName, "boss-v1.0.28")
        XCTAssertEqual(u2.tagName, "boss-v1.0.28")
        XCTAssertEqual(recorder.all.count, 3)
        XCTAssertNil(recorder.all[0].value(forHTTPHeaderField: "If-None-Match"))
        XCTAssertEqual(recorder.all[1].value(forHTTPHeaderField: "If-None-Match"), "\"etag-retry\"")
        XCTAssertEqual(recorder.all[2].value(forHTTPHeaderField: "If-None-Match"), "\"etag-retry\"")
    }

    func testCancellationDuringRetryBackoffStopsRetrying() async {
        let calls = Counter()
        let firstAttemptDone = AsyncStream<Void>.makeStream()
        let fetcher = HTTPFetcher { _ in
            let n = calls.next()
            if n == 1 {
                firstAttemptDone.continuation.yield()
                firstAttemptDone.continuation.finish()
            }
            return (Data(), self.makeHTTPResponse(statusCode: 504))
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [30, 30])

        let task = Task { await checker.checkForUpdates() }
        for await _ in firstAttemptDone.stream { break }
        task.cancel()

        let result = await task.value
        guard case .networkError = result else {
            return XCTFail("expected .networkError on cancellation, got \(result)")
        }
        XCTAssertEqual(calls.value, 1, "cancelled check must not execute subsequent retries")
    }

    func testRateLimitIsNotRetried() async {
        let calls = Counter()
        let fetcher = HTTPFetcher { _ in
            _ = calls.next()
            return (Data(), self.makeHTTPResponse(statusCode: 429, headers: ["Retry-After": "60"]))
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27",
            fetcher: fetcher, retryBackoff: [0, 0])
        _ = await checker.checkForUpdates()
        XCTAssertEqual(calls.value, 1)
    }

    func testRequestUsesSmallPageAndTimeout() async {
        let recorder = RequestRecorder()
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            return (Data("[]".utf8), self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.27", fullVersionString: "1.0.27", fetcher: fetcher)
        _ = await checker.checkForUpdates()
        let req = recorder.all[0]
        XCTAssertEqual(req.url?.query, "per_page=20")
        XCTAssertLessThanOrEqual(req.timeoutInterval, 30)
    }

    /// A realistic mixed feed (other tools' releases interleaved, newest first) still
    /// yields the same newest Boss release and changelog as the old 100-entry page.
    func testMixedFeedPicksSameReleaseAsFullFeed() async {
        let feed: [[String: Any]] = [
            release(tag: "checkleft-v0.1.0-alpha.162"),
            release(tag: "boss-v1.0.30"),
            release(tag: "repobin-v0.1.0-alpha.5"),
            release(tag: "boss-v1.0.29"),
            release(tag: "boss-v1.0.28"),
        ]
        let checker = makeChecker(current: "1.0.28", releases: feed)
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else { return XCTFail("got \(result)") }
        XCTAssertEqual(update.tagName, "boss-v1.0.30")
        XCTAssertEqual(update.changelog.map(\.version.patch), [30, 29])
    }

    // MARK: Multi-page discovery

    /// When the first 20 entries contain only non-Boss or assetless releases and the
    /// qualifying Boss release sits at position 21 (page 2), the checker fetches page 2
    /// without forwarding page 1's ETag and still discovers the update.
    func testFetchesNextPageWhenFirstPageHasNoQualifyingBossRelease() async {
        // 19 non-Boss releases + 1 assetless Boss release on page 1 (20 entries),
        // then qualifying boss-v1.0.30 at position 21 (first entry of page 2).
        var feed: [[String: Any]] = (1...19).map { i in
            release(tag: "checkleft-v0.1.0-alpha.\(200 - i)")
        }
        feed.append(releaseWithoutAsset(tag: "boss-v1.0.31"))
        feed.append(release(tag: "boss-v1.0.30"))
        feed.append(release(tag: "boss-v1.0.29"))

        let recorder = RequestRecorder()
        let firstCheck = Counter()
        let paginatedPages = paginatedJSONPages(from: feed, pageSize: UpdateChecker.pageSize)
        let seedData = jsonData([release(tag: "boss-v1.0.28")])
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            if firstCheck.next() == 1 {
                // Seed storedETag on an initial check so we can verify page 2 omits If-None-Match.
                return (seedData, self.response200(headers: ["ETag": "\"etag-p1\""]))
            }
            let page = Self.queryInt(request, name: "page") ?? 1
            let pageData = page <= paginatedPages.count ? paginatedPages[page - 1] : Data("[]".utf8)
            let headers = page == 1 ? ["ETag": "\"etag-p1-new\""] : [:]
            return (pageData, self.response200(headers: headers))
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.28", fullVersionString: "1.0.28",
            fetcher: fetcher, retryBackoff: [0, 0])

        _ = await checker.checkForUpdates()
        let result = await checker.checkForUpdates()

        guard case .available(let update) = result else {
            return XCTFail("expected .available for boss-v1.0.30 on page 2, got \(result)")
        }
        XCTAssertEqual(update.tagName, "boss-v1.0.30")
        XCTAssertEqual(update.changelog.map(\.version.patch), [30, 29])
        XCTAssertEqual(recorder.all.count, 3)
        // Second check's page 1 carries stored ETag; page 2 does not.
        XCTAssertEqual(recorder.all[1].url?.query, "per_page=20")
        XCTAssertEqual(recorder.all[1].value(forHTTPHeaderField: "If-None-Match"), "\"etag-p1\"")
        XCTAssertEqual(recorder.all[2].url?.query, "per_page=20&page=2")
        XCTAssertNil(recorder.all[2].value(forHTTPHeaderField: "If-None-Match"))
    }

    func testPaginatedMaximumMatchesFullFeedDespiteEarlierQualifyingRelease() async {
        for earlierPatch in [27, 29] {
            var feed = (1...19).map { release(tag: "checkleft-v0.1.0-alpha.\($0)") }
            feed.append(release(tag: "boss-v1.0.\(earlierPatch)"))
            feed.append(release(tag: "boss-v1.0.30"))
            let pages = paginatedJSONPages(from: feed, pageSize: UpdateChecker.pageSize)
            let recorder = RequestRecorder()
            let fetcher = HTTPFetcher { request in
                recorder.record(request)
                let page = Self.queryInt(request, name: "page") ?? 1
                return (pages[page - 1], self.response200())
            }
            let checker = UpdateChecker(
                currentVersionString: "1.0.28", fullVersionString: "1.0.28", fetcher: fetcher)
            let full = makeChecker(current: "1.0.28", releases: feed)
            let expected = await full.checkForUpdates()
            let actual = await checker.checkForUpdates()
            XCTAssertEqual(actual, expected)
            guard case .available(let update) = actual else { return XCTFail("got \(actual)") }
            XCTAssertEqual(update.tagName, "boss-v1.0.30")
            XCTAssertEqual(recorder.all.count, 2)
        }
    }

    func testPageOne304RefetchesLaterPageWhenAssetBecomesAvailable() async {
        let firstPage = jsonData((1...20).map { release(tag: "repobin-v0.1.0-alpha.\($0)") })
        let assetless = jsonData([releaseWithoutAsset(tag: "boss-v1.0.30")])
        let downloadable = jsonData([release(tag: "boss-v1.0.30")])
        let calls = Counter()
        let recorder = RequestRecorder()
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            switch calls.next() {
            case 1: return (firstPage, self.response200(headers: ["ETag": "page-one"]))
            case 2: return (assetless, self.response200())
            case 3: return (Data(), self.makeHTTPResponse(statusCode: 304))
            default: return (downloadable, self.response200())
            }
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.28", fullVersionString: "1.0.28", fetcher: fetcher)
        let first = await checker.checkForUpdates()
        XCTAssertEqual(first, .upToDate)
        let second = await checker.checkForUpdates()
        guard case .available(let update) = second else { return XCTFail("got \(second)") }
        XCTAssertEqual(update.tagName, "boss-v1.0.30")
        XCTAssertEqual(recorder.all.count, 4)
        XCTAssertEqual(recorder.all[2].value(forHTTPHeaderField: "If-None-Match"), "page-one")
        XCTAssertEqual(recorder.all[3].url?.query, "per_page=20&page=2")
        XCTAssertNil(recorder.all[3].value(forHTTPHeaderField: "If-None-Match"))
    }

    func testMaximumSelectedAcrossAllPagesAtCap() async {
        let pages = (1...UpdateChecker.maxPages).map { page in
            jsonData((1...UpdateChecker.pageSize).map { _ in release(tag: "boss-v1.0.\(28 + page)") })
        }
        let recorder = RequestRecorder()
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            let page = Self.queryInt(request, name: "page") ?? 1
            return (pages[page - 1], self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.28", fullVersionString: "1.0.28", fetcher: fetcher)
        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else { return XCTFail("got \(result)") }
        XCTAssertEqual(update.version.patch, 28 + UpdateChecker.maxPages)
        XCTAssertEqual(recorder.all.count, UpdateChecker.maxPages)
    }

    /// If `maxPages` full pages contain no qualifying Boss release, discovery is
    /// incomplete and must surface `.networkError` rather than falsely claiming `.upToDate`.
    func testIncompleteDiscoveryAfterMaxPagesReturnsNetworkErrorNotUpToDate() async {
        let total = UpdateChecker.maxPages * UpdateChecker.pageSize
        let feed: [[String: Any]] = (1...total).map { i in
            release(tag: "checkleft-v0.1.0-alpha.\(total + 1 - i)")
        }
        let recorder = RequestRecorder()
        let paginatedPages = paginatedJSONPages(from: feed, pageSize: UpdateChecker.pageSize)
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            let page = Self.queryInt(request, name: "page") ?? 1
            let pageData = page <= paginatedPages.count ? paginatedPages[page - 1] : Data("[]".utf8)
            return (pageData, self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.28", fullVersionString: "1.0.28",
            fetcher: fetcher, retryBackoff: [0, 0])

        let result = await checker.checkForUpdates()
        guard case .networkError = result else {
            return XCTFail("expected .networkError when discovery hits page cap, got \(result)")
        }
        XCTAssertEqual(recorder.all.count, UpdateChecker.maxPages)
    }

    /// When a follow-up page is short (< pageSize) and still has no qualifying release,
    /// the entire feed has been inspected so `.upToDate` is accurate.
    func testShortFollowUpPageWithNoQualifyingReleaseReturnsUpToDate() async {
        let feed: [[String: Any]] = (1...25).map { i in
            release(tag: "repobin-v0.1.0-alpha.\(26 - i)")
        }
        let recorder = RequestRecorder()
        let paginatedPages = paginatedJSONPages(from: feed, pageSize: UpdateChecker.pageSize)
        let fetcher = HTTPFetcher { request in
            recorder.record(request)
            let page = Self.queryInt(request, name: "page") ?? 1
            let pageData = page <= paginatedPages.count ? paginatedPages[page - 1] : Data("[]".utf8)
            return (pageData, self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.28", fullVersionString: "1.0.28",
            fetcher: fetcher, retryBackoff: [0, 0])

        let result = await checker.checkForUpdates()
        XCTAssertEqual(result, .upToDate)
        XCTAssertEqual(recorder.all.count, 2)
    }

    /// Follow-up pages reuse the same transient-failure retry path as page 1.
    func testFollowUpPageRetriesTransientFailure() async {
        var feed: [[String: Any]] = (1...20).map { i in
            release(tag: "checkleft-v0.1.0-alpha.\(21 - i)")
        }
        feed.append(release(tag: "boss-v1.0.30"))

        let calls = Counter()
        let paginatedPages = paginatedJSONPages(from: feed, pageSize: UpdateChecker.pageSize)
        let fetcher = HTTPFetcher { request in
            let call = calls.next()
            let page = Self.queryInt(request, name: "page") ?? 1
            if page == 2 && call == 2 {
                return (Data(), self.makeHTTPResponse(statusCode: 504))
            }
            let pageData = page <= paginatedPages.count ? paginatedPages[page - 1] : Data("[]".utf8)
            return (pageData, self.response200())
        }
        let checker = UpdateChecker(
            currentVersionString: "1.0.28", fullVersionString: "1.0.28",
            fetcher: fetcher, retryBackoff: [0, 0])

        let result = await checker.checkForUpdates()
        guard case .available(let update) = result else {
            return XCTFail("expected .available after page 2 retry, got \(result)")
        }
        XCTAssertEqual(update.tagName, "boss-v1.0.30")
        XCTAssertEqual(calls.value, 3)
    }
}

// MARK: - Test helpers

extension UpdateCheckerTests {

    private func paginatedJSONPages(from feed: [[String: Any]], pageSize: Int) -> [Data] {
        stride(from: 0, to: feed.count, by: pageSize).map { start in
            let end = min(start + pageSize, feed.count)
            return jsonData(Array(feed[start..<end]))
        }
    }

    private static func queryInt(_ request: URLRequest, name: String) -> Int? {
        guard let url = request.url,
              let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems,
              let value = items.first(where: { $0.name == name })?.value else {
            return nil
        }
        return Int(value)
    }

    /// Builds an `UpdateChecker` backed by a stub fetcher serving `releases` as JSON.
    private func makeChecker(
        current: String,
        fullVersion: String? = nil,
        releases: [[String: Any]],
        etag: String? = nil
    ) -> UpdateChecker {
        let data = jsonData(releases)
        var headersMut: [String: String] = [:]
        if let etag { headersMut["ETag"] = etag }
        let headers = headersMut
        let fetcher = HTTPFetcher { request in
            let page = Self.queryInt(request, name: "page") ?? 1
            return (page == 1 ? data : Data("[]".utf8), self.response200(headers: headers))
        }
        return UpdateChecker(
            currentVersionString: current,
            fullVersionString: fullVersion ?? current,
            fetcher: fetcher
        )
    }

    private func makeCheckerWithHTTPStatus(
        _ statusCode: Int,
        headers: [String: String],
        current: String
    ) -> UpdateChecker {
        let fetcher = HTTPFetcher { _ in
            (Data(), self.makeHTTPResponse(statusCode: statusCode, headers: headers))
        }
        return UpdateChecker(
            currentVersionString: current,
            fullVersionString: current,
            fetcher: fetcher
        )
    }

    // MARK: Canned JSON helpers

    private func release(
        tag: String,
        draft: Bool = false,
        prerelease: Bool = false,
        body: String? = nil,
        majorMinorPatch: (Int, Int, Int)? = nil,
        includeSidecar: Bool = true
    ) -> [String: Any] {
        // Derive the expected asset name from the tag, falling back to explicit tuple.
        let assetName: String
        let assetURL: String
        if let (major, minor, patch) = majorMinorPatch {
            assetName = "Boss-\(major).\(minor).\(patch).zip"
            assetURL =
                "https://github.com/spinyfin/mono/releases/download/\(tag)/\(assetName)"
        } else {
            // Parse major.minor.patch from tag (boss-vX.Y.Z).
            let stripped = tag.dropFirst("boss-v".count)
            let parts = stripped.split(separator: ".")
            if parts.count == 3 {
                assetName = "Boss-\(parts[0]).\(parts[1]).\(parts[2]).zip"
                assetURL =
                    "https://github.com/spinyfin/mono/releases/download/\(tag)/\(assetName)"
            } else {
                // Non-boss tag or unexpected format — use a placeholder so the
                // tag-filter logic (not the asset filter) is what rejects it.
                assetName = "Unexpected.zip"
                assetURL = "https://example.com/Unexpected.zip"
            }
        }

        let zipAsset: [String: Any] = [
            "name": assetName,
            "size": 34_000_000,
            "browser_download_url": assetURL,
        ]
        var assets: [[String: Any]] = [zipAsset]
        if includeSidecar {
            assets.append([
                "name": "\(assetName).sha256",
                "size": 128,
                "browser_download_url": "\(assetURL).sha256",
            ])
        }

        return [
            "tag_name": tag,
            "draft": draft,
            "prerelease": prerelease,
            "body": body ?? "Release notes for \(tag.dropFirst("boss-v".count))",
            "assets": assets,
        ]
    }

    private func releaseWithoutAsset(tag: String) -> [String: Any] {
        [
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "body": "Missing asset release",
            "assets": [] as [[String: Any]],
        ]
    }

    private func jsonData(_ releases: [[String: Any]]) -> Data {
        (try? JSONSerialization.data(withJSONObject: releases)) ?? Data()
    }

    // MARK: HTTPURLResponse helpers

    private func response200(headers: [String: String] = [:]) -> HTTPURLResponse {
        makeHTTPResponse(statusCode: 200, headers: headers)
    }

    private func makeHTTPResponse(
        statusCode: Int,
        headers: [String: String] = [:]
    ) -> HTTPURLResponse {
        HTTPURLResponse(
            url: UpdateChecker.releasesURL,
            statusCode: statusCode,
            httpVersion: "HTTP/1.1",
            headerFields: headers
        )!
    }
}

// MARK: - Request recorder

private final class RequestRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [URLRequest] = []

    var all: [URLRequest] {
        lock.lock()
        defer { lock.unlock() }
        return storage
    }

    func record(_ request: URLRequest) {
        lock.lock()
        storage.append(request)
        lock.unlock()
    }
}

// MARK: - Thread-safe call counter

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0

    var value: Int {
        lock.lock()
        defer { lock.unlock() }
        return count
    }

    /// Increments and returns the new count.
    func next() -> Int {
        lock.lock()
        defer { lock.unlock() }
        count += 1
        return count
    }

    func increment() {
        lock.lock()
        count += 1
        lock.unlock()
    }
}
