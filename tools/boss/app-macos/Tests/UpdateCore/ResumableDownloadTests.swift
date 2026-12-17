import XCTest
@testable import UpdateCore

/// Exercises the resumable transfer against a real loopback HTTP server that drops
/// connections mid-body, so URLSession, the `Range` request, the partial file and
/// the retry loop all run for real.
final class ResumableDownloadTests: XCTestCase {

    private var tempRoot: URL!
    private var partialDirectory: URL { tempRoot.appendingPathComponent("partial", isDirectory: true) }

    override func setUpWithError() throws {
        tempRoot = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent("ResumableDownloadTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempRoot, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempRoot { try? FileManager.default.removeItem(at: tempRoot) }
    }

    // MARK: Resume within an attempt

    func testResumesFromReceivedBytesAfterConnectionDrops() async throws {
        let payload = Self.makePayload(200_000, seed: 1)
        let host = try FakeReleaseHost(payload: payload, drops: [80_000])
        defer { host.server.stop() }
        let sleeps = SleepLog()
        let samples = ProgressSamples()

        let result = try await download(host, payload, sleeps: sleeps, onProgress: { samples.record($0) })

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload, "resumed file must equal the artifact")
        XCTAssertTrue(result.wasResumed)
        let requests = host.requests
        XCTAssertEqual(requests.count, 2)
        XCTAssertNil(requests[0].range, "the first request is a plain GET")
        let resumeStart = try XCTUnwrap(requests[1].rangeStart)
        XCTAssertGreaterThan(resumeStart, 0, "the retry must continue from the bytes already received")
        XCTAssertLessThanOrEqual(resumeStart, 80_000)
        XCTAssertEqual(requests[1].ifRange, "\"v1\"", "resume is validated against the ETag")
        XCTAssertEqual(sleeps.values, [1], "one backoff before the single retry")

        let retrying = samples.values.compactMap { sample -> Double? in
            if case .retrying(let fraction, _, _) = sample { return fraction }
            return nil
        }
        XCTAssertEqual(retrying.count, 1, "the UI is told about the retry")
        XCTAssertEqual(try XCTUnwrap(retrying.first), Double(resumeStart) / Double(payload.count), accuracy: 0.0001)
        XCTAssertEqual(samples.values.last, .determinate(1.0))
    }

    func testBackoffGrowsAcrossConsecutiveFailures() async throws {
        let payload = Self.makePayload(50_000, seed: 2)
        // Three connections die before delivering a body byte, then the host recovers.
        let host = try FakeReleaseHost(payload: payload, drops: [0, 0, 0])
        defer { host.server.stop() }
        let sleeps = SleepLog()

        let result = try await download(host, payload, sleeps: sleeps)

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(sleeps.values, [1, 2, 4])
    }

    // MARK: Retry limit, and resume across attempts

    func testRetryLimitKeepsPartialAndLaterAttemptContinuesIt() async throws {
        let payload = Self.makePayload(200_000, seed: 3)
        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 3, jitterFraction: 0)
        // First connection delivers 60 kB, then every connection dies empty.
        let host = try FakeReleaseHost(payload: payload, drops: [60_000] + Array(repeating: 0, count: 20))
        defer { host.server.stop() }
        let sleeps = SleepLog()

        do {
            _ = try await download(host, payload, policy: policy, sleeps: sleeps)
            XCTFail("expected the retry limit to be reached")
        } catch let error as AssetDownloadError {
            guard case .retriesExhausted(let retries, let percent, _) = error else {
                return XCTFail("expected retriesExhausted, got \(error)")
            }
            XCTAssertEqual(retries, 3)
            let saved = try savedBytes(of: payload, atMost: 60_000)
            XCTAssertEqual(percent, saved * 100 / payload.count)
            let message = try XCTUnwrap(error.errorDescription)
            XCTAssertTrue(message.contains("\(percent)% is saved"), message)
            XCTAssertTrue(message.contains("next time you check for updates"), message)
        }
        XCTAssertEqual(host.requests.count, 4, "the first try plus three retries, then stop")
        XCTAssertEqual(sleeps.values, [1, 2, 4])
        let saved = try savedBytes(of: payload, atMost: 60_000)  // partial kept for the next attempt

        // A later attempt (e.g. after relaunching) continues from the saved bytes.
        host.setDrops([])
        let resumed = try await download(host, payload, policy: policy, sleeps: SleepLog())
        XCTAssertEqual(try Data(contentsOf: resumed.fileURL), payload)
        XCTAssertTrue(resumed.wasResumed)
        XCTAssertEqual(host.requests.last?.rangeStart, saved, "continues exactly where the saved bytes end")
        XCTAssertEqual(host.requests.count, 5, "no bytes are fetched twice")
    }

    func testMakingProgressResetsTheConsecutiveFailureCount() async throws {
        let payload = Self.makePayload(100_000, seed: 4)
        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 1, jitterFraction: 0)
        // Four drops in a row, each after delivering some bytes: more failures than
        // `maxConsecutiveFailures`, but never two without progress between them.
        let host = try FakeReleaseHost(payload: payload, drops: [20_000, 20_000, 20_000, 20_000])
        defer { host.server.stop() }

        let result = try await download(host, payload, policy: policy, sleeps: SleepLog())

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(host.requests.count, 5)
    }

    // MARK: Artifact changed

    func testChangedArtifactIsRestartedWhenServerHonoursIfRange() async throws {
        try await assertChangedArtifactRestarts(honorsIfRange: true)
    }

    /// GitHub's release CDN ignores `If-Range` and answers `206` with the new `ETag`;
    /// the client must notice and refuse to splice the two files together.
    func testChangedArtifactIsRestartedWhenServerIgnoresIfRange() async throws {
        try await assertChangedArtifactRestarts(honorsIfRange: false)
    }

    private func assertChangedArtifactRestarts(honorsIfRange: Bool) async throws {
        let old = Self.makePayload(100_000, seed: 5)
        let new = Self.makePayload(100_000, seed: 6)
        let host = try FakeReleaseHost(
            payload: old, etag: "\"old\"", honorsIfRange: honorsIfRange, drops: [40_000] + Array(repeating: 0, count: 5))
        defer { host.server.stop() }
        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 0, jitterFraction: 0)
        do {
            _ = try await download(host, old, policy: policy, sleeps: SleepLog())
            XCTFail("expected the first attempt to give up")
        } catch is AssetDownloadError {}
        let saved = try savedBytes(of: old, atMost: 40_000)

        // The release is re-uploaded under the same URL: same size, different bytes.
        host.setDrops([])
        host.publish(payload: new, etag: "\"new\"")
        let before = host.requests.count
        let result = try await download(host, new, sleeps: SleepLog())

        XCTAssertEqual(try Data(contentsOf: result.fileURL), new, "must be the new artifact, not a splice")
        XCTAssertFalse(result.wasResumed)
        let after = Array(host.requests.dropFirst(before))
        XCTAssertEqual(after.first?.rangeStart, saved, "the stale partial is offered first")
        if honorsIfRange {
            XCTAssertEqual(after.count, 1, "the host answered the ranged request with the whole new file")
        } else {
            XCTAssertEqual(after.count, 2)
            XCTAssertNil(after.last?.range, "the client noticed the new ETag and fetched again from zero")
        }
    }

    func testPartialForADifferentArtifactKeyIsDiscardedUpFront() async throws {
        let old = Self.makePayload(100_000, seed: 7)
        let host = try FakeReleaseHost(payload: old, drops: [40_000, 0, 0])
        defer { host.server.stop() }
        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 0, jitterFraction: 0)
        _ = try? await download(host, old, policy: policy, sleeps: SleepLog())
        _ = try savedBytes(of: old, atMost: 40_000)

        // Same version, but the release API now reports a different size.
        let resized = Self.makePayload(120_000, seed: 8)
        host.publish(payload: resized, etag: "\"v1\"")
        host.setDrops([])
        let before = host.requests.count
        let result = try await download(host, resized, sleeps: SleepLog())

        XCTAssertEqual(try Data(contentsOf: result.fileURL), resized)
        XCTAssertNil(host.requests[before].range, "a partial for another size is never continued")
    }

    func testPartialForAnotherVersionIsRemoved() async throws {
        let payload = Self.makePayload(50_000, seed: 9)
        let host = try FakeReleaseHost(payload: payload)
        defer { host.server.stop() }
        let store = PartialDownloadStore(directory: partialDirectory)
        let stale = AssetDownloadRequest(url: host.url, version: "1.0.20", expectedSize: 10)
        try store.reset(stale)

        _ = try await download(host, payload, sleeps: SleepLog())

        XCTAssertFalse(FileManager.default.fileExists(atPath: store.partFile(version: "1.0.20").path))
    }

    func testRangeNotSatisfiableRestartsFromZero() async throws {
        let payload = Self.makePayload(60_000, seed: 10)
        let host = try FakeReleaseHost(payload: payload)
        defer { host.server.stop() }
        let store = PartialDownloadStore(directory: partialDirectory)
        let request = AssetDownloadRequest(url: host.url, version: "1.0.28", expectedSize: payload.count)
        let partial = try store.reset(request)
        try payload.prefix(5_000).write(to: partial.file)
        host.rejectNextRangeRequests(times: 1)

        let result = try await download(host, payload, sleeps: SleepLog())

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(host.requests.count, 2)
        XCTAssertEqual(host.requests.first?.rangeStart, 5_000)
        XCTAssertNil(host.requests.last?.range, "after the 416 the file is fetched again from zero")
        XCTAssertFalse(result.wasResumed)
    }

    // MARK: Non-retryable errors

    func testNotFoundIsNotRetriedAndDropsThePartial() async throws {
        let payload = Self.makePayload(50_000, seed: 11)
        let host = try FakeReleaseHost(payload: payload)
        defer { host.server.stop() }
        host.failRequests(withStatus: 404)
        let sleeps = SleepLog()

        do {
            _ = try await download(host, payload, sleeps: sleeps)
            XCTFail("expected a 404 failure")
        } catch let error as AssetDownloadError {
            XCTAssertEqual(error, .httpStatus(404))
        }
        XCTAssertEqual(host.requests.count, 1)
        XCTAssertTrue(sleeps.values.isEmpty)
        XCTAssertFalse(FileManager.default.fileExists(atPath: partialDirectory.appendingPathComponent("1.0.28.part").path))
    }

    func testServerUnavailableIsRetried() async throws {
        let payload = Self.makePayload(50_000, seed: 12)
        let host = try FakeReleaseHost(payload: payload)
        defer { host.server.stop() }
        host.failRequests(withStatus: 503, times: 2)
        let sleeps = SleepLog()

        let result = try await download(host, payload, sleeps: sleeps)

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(host.requests.count, 3)
        XCTAssertEqual(sleeps.values, [1, 2])
    }

    func testUnreachableHostFailsAfterTheRetryBudget() async throws {
        let payload = Self.makePayload(1_000, seed: 13)
        let host = try FakeReleaseHost(payload: payload)
        let unreachable = host.url
        host.server.stop()  // nothing listens on this port any more
        let sleeps = SleepLog()
        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 2, jitterFraction: 0)
        let downloader = AssetDownloader.resumable(
            partialDirectory: partialDirectory, policy: policy, stallTimeout: 5, sleep: { sleeps.record($0) })

        do {
            _ = try await downloader.download(
                AssetDownloadRequest(url: unreachable, version: "1.0.28", expectedSize: payload.count), { _ in })
            XCTFail("expected failure")
        } catch let error as AssetDownloadError {
            guard case .retriesExhausted(let retries, let percent, _) = error else {
                return XCTFail("expected retriesExhausted, got \(error)")
            }
            XCTAssertEqual(retries, 2)
            XCTAssertEqual(percent, 0)
        }
        XCTAssertEqual(sleeps.values, [1, 2])
    }

    // MARK: Response rules

    func testResponseRules() {
        func decide(
            _ status: Int, range: String? = nil, etag: String? = nil, modified: String? = nil,
            offset: Int = 1000, size: Int = 5000, storedETag: String? = "\"a\"", storedModified: String? = nil
        ) -> RangeResponseDecision {
            RangeResponseRules.decide(
                RangeResponseInfo(status: status, contentRange: range, etag: etag, lastModified: modified),
                offset: offset, expectedSize: size, storedETag: storedETag, storedLastModified: storedModified)
        }
        XCTAssertEqual(decide(206, range: "bytes 1000-4999/5000", etag: "\"a\""), .append)
        XCTAssertEqual(decide(200), .writeFromStart)
        XCTAssertEqual(decide(206, range: "bytes 1000-4999/5000", etag: "\"b\""), .restartFromZero(reason: "ETag changed"))
        XCTAssertEqual(decide(206, range: "bytes 1000-4999/5000"), .restartFromZero(reason: "ETag changed"),
                       "a missing validator cannot confirm the file is unchanged")
        XCTAssertEqual(decide(206, range: "bytes 0-4999/5000", etag: "\"a\""),
                       .restartFromZero(reason: "server resumed at 0, expected 1000"))
        XCTAssertEqual(decide(206, range: "bytes 1000-5999/6000", etag: "\"a\""),
                       .restartFromZero(reason: "artifact is 6000 bytes, expected 5000"))
        XCTAssertEqual(decide(206, etag: "\"a\""), .restartFromZero(reason: "206 without a usable Content-Range"))
        XCTAssertEqual(
            decide(206, range: "bytes 1000-4999/5000", modified: "Tue", storedETag: nil, storedModified: "Tue"), .append)
        XCTAssertEqual(
            decide(206, range: "bytes 1000-4999/5000", modified: "Wed", storedETag: nil, storedModified: "Tue"),
            .restartFromZero(reason: "Last-Modified changed"))
        XCTAssertEqual(
            decide(206, range: "bytes 1000-4999/5000", storedETag: nil, storedModified: nil), .append,
            "no validator was ever seen, so the artifact key (URL + size) is all there is")
        XCTAssertEqual(decide(416), .restartFromZero(reason: "range not satisfiable at offset 1000"))
        XCTAssertEqual(decide(416, offset: 0), .fatal(status: 416))
        XCTAssertEqual(decide(503), .retryable(status: 503))
        XCTAssertEqual(decide(404), .fatal(status: 404))
    }

    func testContentRangeAndIfRangeParsing() throws {
        let parsed = try XCTUnwrap(RangeResponseRules.parseContentRange("bytes 10-99/100"))
        XCTAssertEqual([parsed.start, parsed.end, parsed.total ?? -1], [10, 99, 100])
        XCTAssertNil(try XCTUnwrap(RangeResponseRules.parseContentRange("bytes 10-99/*")).total)
        XCTAssertNil(RangeResponseRules.parseContentRange("bytes */100"))
        XCTAssertNil(RangeResponseRules.parseContentRange(nil))
        XCTAssertEqual(RangeResponseRules.ifRangeValidator(etag: "\"a\"", lastModified: "Tue"), "\"a\"")
        XCTAssertEqual(RangeResponseRules.ifRangeValidator(etag: "W/\"a\"", lastModified: "Tue"), "Tue")
    }

    func testRetryDelaysDoubleUpToTheCap() {
        let policy = DownloadRetryPolicy(jitterFraction: 0)
        XCTAssertEqual((1...8).map { policy.delay(forRetry: $0) }, [1, 2, 4, 8, 16, 30, 30, 30])
        let jittery = DownloadRetryPolicy(jitterFraction: 0.2)
        for _ in 0..<50 {
            let delay = jittery.delay(forRetry: 3)
            XCTAssertTrue((3.2...4.8).contains(delay), "\(delay)")
        }
    }

    func testRetryNoteReadsAsProgress() {
        let progress = DownloadProgress.retrying(fraction: 0.639, attempt: 2, maxAttempts: 6)
        XCTAssertEqual(progress.retryNote, "Retrying… 63% downloaded")
        XCTAssertEqual(progress.fraction, 0.639)
        XCTAssertNil(DownloadProgress.determinate(0.5).retryNote)
        XCTAssertNil(DownloadProgress.indeterminate.fraction)
    }

    // MARK: Cross-source partial identity and per-source validators

    func testPartialIdentifiedByVersionSizeAndSHA256ResumesAcrossDifferentURLs() throws {
        let store = PartialDownloadStore(directory: partialDirectory)
        let sha = String(repeating: "a", count: 64)
        let r2URL = URL(string: "https://downloads.dubh.dev/boss/v1.0.28/aaaaaaaaaaaaaaaa/Boss-1.0.28.zip")!
        let ghURL = URL(string: "https://github.com/spinyfin/mono/releases/download/boss-v1.0.28/Boss-1.0.28.zip")!

        let r2Req = AssetDownloadRequest(
            url: r2URL, version: "1.0.28", expectedSize: 1000,
            sources: [ReleaseSourceAsset(source: .r2, assetURL: r2URL, sha256: sha)],
            expectedSHA256: sha)
        let started = try store.prepare(for: r2Req)
        try Data(repeating: 0xAB, count: 400).write(to: started.file)
        store.recordValidators(etag: "\"r2-etag\"", lastModified: "Mon", for: r2Req, source: .r2)

        // Switching to GitHub with the same version, size, and sha256 keeps the 400 bytes
        // and does NOT expose R2's ETag under `.github`.
        let ghReq = AssetDownloadRequest(
            url: ghURL, version: "1.0.28", expectedSize: 1000,
            sources: [ReleaseSourceAsset(source: .github, assetURL: ghURL, sha256: sha)],
            expectedSHA256: sha)
        let resumed = try store.prepare(for: ghReq)
        XCTAssertEqual(resumed.offset, 400)
        XCTAssertEqual(resumed.validators(for: .r2)?.etag, "\"r2-etag\"")
        XCTAssertNil(resumed.validators(for: .github))

        store.recordValidators(etag: "\"gh-etag\"", lastModified: "Tue", for: ghReq, source: .github)
        let both = store.current(for: ghReq)
        XCTAssertEqual(both.validators(for: .r2)?.etag, "\"r2-etag\"")
        XCTAssertEqual(both.validators(for: .github)?.etag, "\"gh-etag\"")

        // Different sha256 discards the partial.
        let differentSHA = String(repeating: "b", count: 64)
        let changedReq = AssetDownloadRequest(
            url: ghURL, version: "1.0.28", expectedSize: 1000,
            sources: [ReleaseSourceAsset(source: .github, assetURL: ghURL, sha256: differentSHA)],
            expectedSHA256: differentSHA)
        let reset = try store.prepare(for: changedReq)
        XCTAssertEqual(reset.offset, 0)
        XCTAssertTrue(reset.validatorsBySource.isEmpty)
    }

    func testPartialWithoutKnownSHA256RemainsBoundToURL() throws {
        let store = PartialDownloadStore(directory: partialDirectory)
        let urlA = URL(string: "https://example.invalid/a/Boss-1.0.28.zip")!
        let urlB = URL(string: "https://example.invalid/b/Boss-1.0.28.zip")!

        let reqA = AssetDownloadRequest(url: urlA, version: "1.0.28", expectedSize: 1000)
        let started = try store.prepare(for: reqA)
        try Data(repeating: 0xCD, count: 300).write(to: started.file)

        // Same URL keeps bytes.
        XCTAssertEqual(try store.prepare(for: reqA).offset, 300)

        // Different URL without sha256 discards bytes.
        let reqB = AssetDownloadRequest(url: urlB, version: "1.0.28", expectedSize: 1000)
        XCTAssertEqual(try store.prepare(for: reqB).offset, 0)

        // Partial saved with sha256 is NOT reused by a request without sha256 (and vice versa).
        let sha = String(repeating: "c", count: 64)
        let shaReq = AssetDownloadRequest(url: urlA, version: "1.0.28", expectedSize: 1000, expectedSHA256: sha)
        let shaPart = try store.prepare(for: shaReq)
        try Data(repeating: 0xEF, count: 250).write(to: shaPart.file)
        XCTAssertEqual(try store.prepare(for: reqA).offset, 0)
    }

    func testResponseRulesRejects200WithMismatchedContentLength() {
        let decision = RangeResponseRules.decide(
            RangeResponseInfo(status: 200, contentLength: 4999),
            offset: 0, expectedSize: 5000, storedETag: nil, storedLastModified: nil
        )
        XCTAssertEqual(decision, .restartFromZero(reason: "artifact is 4999 bytes, expected 5000"))
    }

    // MARK: Helpers

    private func download(
        _ host: FakeReleaseHost, _ payload: Data,
        policy: DownloadRetryPolicy = DownloadRetryPolicy(jitterFraction: 0),
        sleeps: SleepLog,
        onProgress: @escaping @Sendable (DownloadProgress) -> Void = { _ in }
    ) async throws -> AssetDownloadResult {
        let downloader = AssetDownloader.resumable(
            partialDirectory: partialDirectory, policy: policy, stallTimeout: 10, sleep: { sleeps.record($0) })
        return try await downloader.download(
            AssetDownloadRequest(url: host.url, version: "1.0.28", expectedSize: payload.count), onProgress)
    }

    /// The partial file's length, after checking it is a non-empty prefix of `payload`
    /// no longer than `limit` (a drop can lose the last bytes still in flight, so the
    /// exact length varies).
    private func savedBytes(of payload: Data, atMost limit: Int) throws -> Int {
        let saved = try Data(contentsOf: partialDirectory.appendingPathComponent("1.0.28.part"))
        XCTAssertGreaterThan(saved.count, 0, "bytes received before the drop are kept")
        XCTAssertLessThanOrEqual(saved.count, limit)
        XCTAssertEqual(saved, payload.prefix(saved.count), "kept bytes are an exact prefix of the artifact")
        return saved.count
    }

    static func makePayload(_ count: Int, seed: UInt8) -> Data {
        Data((0..<count).map { UInt8(truncatingIfNeeded: $0 &* 31 &+ ($0 >> 8) &+ Int(seed)) })
    }
}

// MARK: - Recorders

final class SleepLog: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [TimeInterval] = []
    var values: [TimeInterval] { lock.lock(); defer { lock.unlock() }; return storage }
    func record(_ seconds: TimeInterval) { lock.lock(); storage.append(seconds); lock.unlock() }
}

final class ProgressSamples: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [DownloadProgress] = []
    var values: [DownloadProgress] { lock.lock(); defer { lock.unlock() }; return storage }
    func record(_ sample: DownloadProgress) { lock.lock(); storage.append(sample); lock.unlock() }
}
