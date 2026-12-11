import XCTest
@testable import UpdateCore

final class DownloadThroughputTests: XCTestCase {
    private var directory: URL!

    override func setUpWithError() throws {
        directory = URL(fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory())
            .appendingPathComponent("DownloadThroughputTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try FileManager.default.removeItem(at: directory)
    }

    func testTricklingConnectionResumesOnNewConnection() async throws {
        try await assertTrickleRecovers(unpacedPrefix: 0)
    }

    func testConnectionSlowingAfterFastStartResumesOnNewConnection() async throws {
        try await assertTrickleRecovers(unpacedPrefix: 2 * 1024 * 1024)
    }

    private func assertTrickleRecovers(unpacedPrefix: Int) async throws {
        let payload = ResumableDownloadTests.makePayload(unpacedPrefix + 512 * 1024, seed: 17)
        let server = try RangeTestServer { request, index in
            let start = request.rangeStart ?? 0
            var headers = ["ETag": "\"stable\""]
            if start > 0 { headers["Content-Range"] = "bytes \(start)-\(payload.count - 1)/\(payload.count)" }
            return .init(
                status: start > 0 ? 206 : 200, headers: headers,
                body: Data(payload.dropFirst(start)),
                // 40 KiB/s: bytes keep arriving, so the inactivity timeout never fires.
                chunkDelayMicroseconds: index == 0 ? 200_000 : 0, unpacedPrefix: unpacedPrefix)
        }
        defer { server.stop() }
        let samples = ProgressSamples()
        let downloader = AssetDownloader.resumable(
            partialDirectory: directory, stallTimeout: 1, sleep: { _ in })
        let start = ProcessInfo.processInfo.systemUptime
        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { samples.record($0) })
        let elapsed = ProcessInfo.processInfo.systemUptime - start

        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertTrue(result.wasResumed)
        XCTAssertEqual(server.requests.count, 2, "each request uses a distinct accepted TCP connection")
        let resumed = try XCTUnwrap(server.requests.last?.rangeStart)
        XCTAssertGreaterThan(resumed, 0)
        XCTAssertLessThan(resumed, payload.count)
        XCTAssertEqual(server.requests.last?.ifRange, "\"stable\"")
        XCTAssertTrue(samples.values.contains { if case .retrying = $0 { return true }; return false })
        XCTAssertEqual(samples.values.last, .determinate(1))
        XCTAssertLessThan(elapsed, 8, "must recover before the trickling response can finish")
        print("Trickle recovery: \(payload.count) bytes in \(elapsed) s")
    }

    func testUserCancellationDoesNotRetry() async throws {
        let payload = Data(repeating: 0x5a, count: 512 * 1024)
        let server = try RangeTestServer { _, _ in
            .init(body: payload, chunkDelayMicroseconds: 200_000)
        }
        defer { server.stop() }
        let progress = expectation(description: "received body bytes")
        progress.assertForOverFulfill = false
        let downloader = AssetDownloader.resumable(partialDirectory: directory, stallTimeout: 1)
        let task = Task {
            try await downloader.download(
                .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in progress.fulfill() })
        }
        await fulfillment(of: [progress], timeout: 5)
        task.cancel()
        do {
            _ = try await task.value
            XCTFail("user cancellation must stop the download")
        } catch is CancellationError {}
        XCTAssertEqual(server.requests.count, 1)
    }

    func testHealthy100MiBDownloadThroughput() async throws {
        let payload = Data(repeating: 0x5a, count: 100 * 1024 * 1024)
        let server = try RangeTestServer { _, _ in
            .init(body: payload, chunkSize: 256 * 1024, chunkDelayMicroseconds: 0)
        }
        defer { server.stop() }
        let downloader = AssetDownloader.resumable(partialDirectory: directory)
        let start = ProcessInfo.processInfo.systemUptime
        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in })
        let elapsed = ProcessInfo.processInfo.systemUptime - start
        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(server.requests.count, 1)
        XCTAssertFalse(result.wasResumed)
        XCTAssertLessThan(elapsed, 20, "loopback download must exceed 5 MiB/s, with ample CI headroom")
        print("Healthy download: 100 MiB in \(elapsed) s (\(100 / elapsed) MiB/s)")
    }

    func testHealthyPacedConnectionSurvivesMultipleWindows() async throws {
        let payload = Data(repeating: 0x5a, count: 512 * 1024)
        let server = try RangeTestServer { _, _ in
            .init(body: payload, chunkDelayMicroseconds: 40_000)
        }
        defer { server.stop() }
        let downloader = AssetDownloader.resumable(partialDirectory: directory, stallTimeout: 1)
        let result = try await downloader.download(
            .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in })
        XCTAssertEqual(try Data(contentsOf: result.fileURL), payload)
        XCTAssertEqual(server.requests.count, 1, "healthy progress must reset the measurement window")
    }

    func testPersistentlySlowConnectionsRespectRetryBudgetAndKeepPartial() async throws {
        let payload = Data(repeating: 0x5a, count: 512 * 1024)
        let server = try RangeTestServer { request, _ in
            let start = request.rangeStart ?? 0
            return .init(
                status: start > 0 ? 206 : 200,
                headers: ["Content-Range": "bytes \(start)-\(payload.count - 1)/\(payload.count)"],
                body: Data(payload.dropFirst(start)), chunkDelayMicroseconds: 200_000)
        }
        defer { server.stop() }
        let downloader = AssetDownloader.resumable(
            partialDirectory: directory, policy: .init(maxTotalRetries: 1),
            stallTimeout: 1, sleep: { _ in })
        do {
            _ = try await downloader.download(
                .init(url: server.url(), version: "1.0.28", expectedSize: payload.count), { _ in })
            XCTFail("persistently slow connections must exhaust the bounded retry budget")
        } catch let error as AssetDownloadError {
            guard case .retriesExhausted(let retries, _, let lastError) = error else {
                return XCTFail("unexpected error: \(error)")
            }
            XCTAssertEqual(retries, 1)
            XCTAssertTrue(lastError.contains("connection slowed"))
        }
        XCTAssertEqual(server.requests.count, 2)
        let saved = try Data(contentsOf: directory.appendingPathComponent("1.0.28.part"))
        XCTAssertGreaterThan(saved.count, 0)
        XCTAssertLessThan(saved.count, payload.count)
        XCTAssertEqual(saved, payload.prefix(saved.count))
    }
}
