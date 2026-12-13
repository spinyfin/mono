import XCTest
@testable import UpdateCore

/// Stall detection and slow-connection replacement in the resumable transfer, run
/// against a loopback server that can go silent mid-body (connection held open) or
/// never answer at all. `stallTimeout` is 1 s here; production uses 30 s.
final class DownloadStallTests: XCTestCase {
    private var directory: URL!

    /// A connection that sends a burst and then goes silent is also slow over its
    /// first throughput window, and whichever check ticks first replaces it. Tests
    /// that assert on the stall path set a negligible minimum rate so only the
    /// no-data watchdog can fire.
    private static let onlyStallsDetected: Double = 1

    override func setUpWithError() throws {
        directory = URL(fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory())
            .appendingPathComponent("DownloadStallTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: directory)
    }

    func testSilentConnectionIsAbandonedAndResumedOnANewOne() async throws {
        let payload = ResumableDownloadTests.makePayload(300_000, seed: 41)
        let server = try rangedServer(payload) { index, response in
            // The first connection delivers 40 kB, then goes silent but stays open,
            // which never trips a "connection lost" error on its own.
            if index == 0 { response.stallAfter = 40_000 }
        }
        defer { server.stop() }
        let samples = ProgressSamples()
        let log = UpdateLog(directory: directory.appendingPathComponent("log"))
        let downloader = AssetDownloader.resumable(
            partialDirectory: directory.appendingPathComponent("partial"), stallTimeout: 1,
            minimumBytesPerSecond: Self.onlyStallsDetected, log: log, sleep: { _ in })

        let start = ProcessInfo.processInfo.systemUptime
        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { samples.record($0) })
        let elapsed = ProcessInfo.processInfo.systemUptime - start

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(server.requests.count, 2)
        let resumed = try XCTUnwrap(server.requests.last?.rangeStart)
        XCTAssertGreaterThan(resumed, 0)
        XCTAssertLessThanOrEqual(resumed, 40_000)
        XCTAssertTrue(samples.values.contains { if case .retrying = $0 { return true }; return false },
                      "the UI is told the download is retrying")
        XCTAssertEqual(samples.values.last, .determinate(1))
        XCTAssertLessThan(elapsed, 10, "the stall is detected after about one stall timeout, not URLSession's backstop")
        let stall = try XCTUnwrap(log.allRecords().first { $0.event == "stall" })
        XCTAssertEqual(stall.detail["error"], "no data arrived for 1 seconds")
    }

    func testServerThatNeverAnswersIsAbandoned() async throws {
        let payload = ResumableDownloadTests.makePayload(50_000, seed: 42)
        let server = try rangedServer(payload) { index, response in
            if index == 0 { response.stallBeforeResponse = true }
        }
        defer { server.stop() }
        let downloader = AssetDownloader.resumable(
            partialDirectory: directory.appendingPathComponent("partial"), stallTimeout: 1,
            minimumBytesPerSecond: Self.onlyStallsDetected, sleep: { _ in })

        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in })

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(server.requests.count, 2)
        XCTAssertNil(server.requests.last?.range, "nothing was saved, so the retry starts from zero")
    }

    func testRepeatedStallsEndInAStalledErrorAndKeepTheSavedBytes() async throws {
        let payload = ResumableDownloadTests.makePayload(200_000, seed: 43)
        // The first connection saves 50 kB; every later one goes silent immediately.
        let server = try rangedServer(payload) { index, response in
            response.stallAfter = index == 0 ? 50_000 : 0
        }
        defer { server.stop() }
        let sleeps = SleepLog()
        let partialDirectory = directory.appendingPathComponent("partial")
        let downloader = AssetDownloader.resumable(
            partialDirectory: partialDirectory,
            policy: DownloadRetryPolicy(maxStallRetries: 2, jitterFraction: 0),
            stallTimeout: 1, minimumBytesPerSecond: Self.onlyStallsDetected, sleep: { sleeps.record($0) })

        do {
            _ = try await downloader.download(
                .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in })
            XCTFail("a download that keeps stalling must fail, never report success")
        } catch let error as AssetDownloadError {
            guard case .stalled(let seconds, let attempts, let percent) = error else {
                return XCTFail("expected .stalled, got \(error)")
            }
            XCTAssertEqual(seconds, 1)
            XCTAssertEqual(attempts, 3, "the stall that saved bytes, then two empty ones")
            XCTAssertEqual(percent, 25)
            XCTAssertTrue(error.localizedDescription.contains("no data arrived for 1 seconds"),
                          error.localizedDescription)
            XCTAssertTrue(error.localizedDescription.contains("25% is saved"), error.localizedDescription)
        }
        XCTAssertEqual(server.requests.count, 3, "the stall budget is two retries")
        XCTAssertEqual(sleeps.values, [1, 2], "retries back off like any other network failure")
        let saved = try Data(contentsOf: partialDirectory.appendingPathComponent("1.0.28.part"))
        XCTAssertEqual(saved, payload.prefix(50_000), "Retry continues from the saved bytes")
    }

    func testHealthySlowDownloadNeverTriggersTheStallTimeout() async throws {
        let payload = ResumableDownloadTests.makePayload(48 * 1024, seed: 44)
        // About 13 KB/s: one 4 KiB chunk every 0.3 s, well inside the 1 s stall timeout.
        let server = try RangeTestServer { _, _ in
            .init(body: payload, chunkSize: 4 * 1024, chunkDelayMicroseconds: 300_000)
        }
        defer { server.stop() }
        let downloader = AssetDownloader.resumable(
            partialDirectory: directory.appendingPathComponent("partial"),
            policy: DownloadRetryPolicy(maxStallRetries: 0),
            stallTimeout: 1, minimumBytesPerSecond: 1024, sleep: { _ in })

        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in })

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(server.requests.count, 1, "a download that keeps delivering bytes is never abandoned")
    }

    func testSlowConnectionIsReplacedMoreThanOnce() async throws {
        let payload = ResumableDownloadTests.makePayload(512 * 1024, seed: 45)
        // The first two connections trickle at about 40 KiB/s; the third is healthy.
        let server = try rangedServer(payload) { index, response in
            if index < 2 { response.chunkDelayMicroseconds = 200_000 }
        }
        defer { server.stop() }
        let samples = ProgressSamples()
        let downloader = AssetDownloader.resumable(
            partialDirectory: directory.appendingPathComponent("partial"),
            policy: DownloadRetryPolicy(maxTotalRetries: 0),
            stallTimeout: 1, sleep: { _ in })

        let start = ProcessInfo.processInfo.systemUptime
        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { samples.record($0) })
        let elapsed = ProcessInfo.processInfo.systemUptime - start

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(server.requests.count, 3, "a second slow connection is replaced too")
        XCTAssertTrue(server.requests.dropFirst().allSatisfy { ($0.rangeStart ?? 0) > 0 })
        let recoveries = samples.values.compactMap { sample -> Int? in
            if case .retrying(_, let attempt, _) = sample { return attempt }
            return nil
        }
        XCTAssertEqual(recoveries, [1, 2])
        XCTAssertLessThan(elapsed, 8, "the trickling connections alone would take over 12 s")
    }

    // MARK: Helpers

    /// A server for `payload` honouring `Range: bytes=N-`, with per-request tweaks.
    private func rangedServer(
        _ payload: Data,
        tweak: @escaping @Sendable (Int, inout RangeTestServer.Response) -> Void
    ) throws -> RangeTestServer {
        try RangeTestServer { request, index in
            let start = request.rangeStart ?? 0
            var headers = ["ETag": "\"stable\""]
            if start > 0 { headers["Content-Range"] = "bytes \(start)-\(payload.count - 1)/\(payload.count)" }
            var response = RangeTestServer.Response(
                status: start > 0 ? 206 : 200, headers: headers, body: Data(payload.dropFirst(start)))
            tweak(index, &response)
            return response
        }
    }
}
