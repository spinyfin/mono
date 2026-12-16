import CryptoKit
import XCTest
@testable import UpdateCore

final class SourceRaceTests: XCTestCase {

    private var tempRoot: URL!

    override func setUpWithError() throws {
        tempRoot = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent("SourceRaceTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempRoot, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempRoot { try? FileManager.default.removeItem(at: tempRoot) }
    }

    // MARK: Sample race against two local servers

    func testFasterR2WinsSampleCancelsSlowGitHubAndLogsRace() async throws {
        let payload = ResumableDownloadTests.makePayload(256 * 1024, seed: 51)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-v1\"", chunkDelayMicroseconds: 5_000)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-v1\"", chunkDelayMicroseconds: 150_000)
        defer { r2.server.stop(); github.server.stop() }
        let log = UpdateLog(directory: tempRoot.appendingPathComponent("log"))

        let sampleSize = 64 * 1024
        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 0,
            expectedSize: payload.count,
            sampleSize: sampleSize,
            raceTimeout: 5,
            log: log,
            attemptID: "upd-1-race",
            fromVersion: VersionTuple(major: 1, minor: 0, patch: 27),
            toVersion: VersionTuple(major: 1, minor: 0, patch: 28)
        )

        let winner = try XCTUnwrap(outcome.winner)
        XCTAssertEqual(winner.source.source, .r2)
        XCTAssertEqual(outcome.reason, "sample-complete")
        XCTAssertEqual(winner.data, payload.prefix(sampleSize))
        XCTAssertEqual(winner.etag, "\"r2-v1\"")
        XCTAssertTrue(outcome.droppedSources.isEmpty)
        XCTAssertEqual(r2.requests.first?.range, "bytes=0-\(sampleSize - 1)")
        XCTAssertEqual(github.requests.first?.range, "bytes=0-\(sampleSize - 1)")

        let raceRecord = try XCTUnwrap(log.allRecords().first { $0.stage == "download" && $0.event == "race" })
        XCTAssertEqual(raceRecord.attempt, "upd-1-race")
        XCTAssertEqual(raceRecord.detail["winner"], "r2")
        XCTAssertEqual(raceRecord.detail["reason"], "sample-complete")
        XCTAssertEqual(raceRecord.detail["r2Bytes"], String(sampleSize))
    }

    func testFasterGitHubWinsWhenR2IsSlow() async throws {
        let payload = ResumableDownloadTests.makePayload(256 * 1024, seed: 52)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-v1\"", chunkDelayMicroseconds: 100_000)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-v1\"", chunkDelayMicroseconds: 0)
        defer { r2.server.stop(); github.server.stop() }

        let sampleSize = 64 * 1024
        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 32 * 1024,
            expectedSize: payload.count,
            sampleSize: sampleSize,
            raceTimeout: 5
        )

        let winner = try XCTUnwrap(outcome.winner)
        XCTAssertEqual(winner.source.source, .github)
        XCTAssertEqual(outcome.reason, "sample-complete")
        XCTAssertEqual(winner.data, Data(payload[(32 * 1024)..<(96 * 1024)]))
        XCTAssertEqual(winner.etag, "\"gh-v1\"")
    }

    func testRaceTimeoutPicksSourceWithMoreBytes() async throws {
        let payload = ResumableDownloadTests.makePayload(512 * 1024, seed: 53)
        let sha = sha256Hex(payload)
        // Neither source finishes 512 KiB within 0.8 s, but GitHub delivers much more than R2.
        let r2 = try FakeReleaseHost(
            payload: payload, etag: "\"r2\"", chunkSize: 4 * 1024, chunkDelayMicroseconds: 400_000)
        let github = try FakeReleaseHost(
            payload: payload, etag: "\"gh\"", chunkSize: 16 * 1024, chunkDelayMicroseconds: 30_000)
        defer { r2.server.stop(); github.server.stop() }

        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 0,
            expectedSize: payload.count,
            sampleSize: 512 * 1024,
            raceTimeout: 0.8
        )

        let winner = try XCTUnwrap(outcome.winner)
        XCTAssertEqual(winner.source.source, .github)
        XCTAssertEqual(outcome.reason, "timeout-more-bytes")
        XCTAssertGreaterThan(winner.data.count, 0)
        XCTAssertLessThan(winner.data.count, 512 * 1024)
        XCTAssertEqual(winner.data, payload.prefix(winner.data.count))
    }

    func testRaceTimeoutWithZeroBytesFromBothSignalsStall() async throws {
        let payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 54)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload)
        let github = try FakeReleaseHost(payload: payload)
        r2.setStallBeforeResponse([true])
        github.setStallBeforeResponse([true])
        defer { r2.server.stop(); github.server.stop() }

        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 0,
            expectedSize: payload.count,
            sampleSize: 32 * 1024,
            raceTimeout: 0.4
        )

        XCTAssertNil(outcome.winner)
        XCTAssertEqual(outcome.reason, "timeout-no-bytes")
        XCTAssertTrue(outcome.timedOutWithNoBytes)
        XCTAssertTrue(outcome.droppedSources.isEmpty)
    }

    func testRetryableErrorOnOneSourceLetsOtherWinWithoutDropping() async throws {
        let payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 55)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload)
        let github = try FakeReleaseHost(payload: payload, chunkDelayMicroseconds: 30_000)
        r2.failRequests(withStatus: 503)
        defer { r2.server.stop(); github.server.stop() }

        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 0,
            expectedSize: payload.count,
            sampleSize: 32 * 1024,
            raceTimeout: 5
        )

        XCTAssertEqual(outcome.winner?.source.source, .github)
        XCTAssertTrue(outcome.droppedSources.isEmpty, "503 is transient and must not drop the source")
    }

    func testNonRetryableOrBadMetadataDropsOffendingSourceWhileOtherWins() async throws {
        let payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 56)
        let sha = sha256Hex(payload)

        // 404, 403, wrong size, and wrong range all drop the offending source.
        for scenario in ["404", "403", "wrong-size", "wrong-range"] {
            let r2 = try FakeReleaseHost(payload: payload)
            // Pace GitHub slightly so R2's immediate error/header response always arrives
            // before GitHub completes the 32 KiB sample and cancels R2.
            let github = try FakeReleaseHost(payload: payload, chunkDelayMicroseconds: 30_000)
            defer { r2.server.stop(); github.server.stop() }

            switch scenario {
            case "404": r2.failRequests(withStatus: 404)
            case "403": r2.failRequests(withStatus: 403)
            case "wrong-size": r2.setAdvertisedTotalOverride(payload.count + 99)
            case "wrong-range": r2.setRangeStartBias(10)
            default: break
            }

            let outcome = try await SourceRace.run(
                candidates: [
                    ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                    ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
                ],
                offset: 0,
                expectedSize: payload.count,
                sampleSize: 32 * 1024,
                raceTimeout: 5
            )

            XCTAssertEqual(outcome.winner?.source.source, .github, "scenario \(scenario)")
            XCTAssertEqual(outcome.droppedSources.map(\.source), [.r2], "scenario \(scenario)")
        }
    }

    func testPerSourceValidatorsSentOnlyToIssuingSourceAndChangedETagDropsSource() async throws {
        let payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 57)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-new\"", honorsIfRange: false)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-v1\"", chunkDelayMicroseconds: 30_000)
        defer { r2.server.stop(); github.server.stop() }

        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 32 * 1024,
            expectedSize: payload.count,
            sampleSize: 32 * 1024,
            raceTimeout: 5,
            validators: [
                .r2: .init(etag: "\"r2-old\"", lastModified: nil),
                .github: .init(etag: "\"gh-v1\"", lastModified: nil),
            ]
        )

        XCTAssertEqual(r2.requests.first?.ifRange, "\"r2-old\"")
        XCTAssertEqual(github.requests.first?.ifRange, "\"gh-v1\"")
        XCTAssertEqual(outcome.winner?.source.source, .github)
        XCTAssertEqual(outcome.droppedSources.map(\.source), [.r2])
    }

    func testClampsSampleToRemainingBytes() async throws {
        let payload = ResumableDownloadTests.makePayload(36 * 1024, seed: 58)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, chunkDelayMicroseconds: 0)
        let github = try FakeReleaseHost(payload: payload, chunkDelayMicroseconds: 80_000)
        defer { r2.server.stop(); github.server.stop() }

        let outcome = try await SourceRace.run(
            candidates: [
                ReleaseSourceAsset(source: .r2, assetURL: r2.url, sha256: sha),
                ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha),
            ],
            offset: 12 * 1024,
            expectedSize: payload.count,
            sampleSize: 4 * 1024 * 1024,
            raceTimeout: 5
        )

        let winner = try XCTUnwrap(outcome.winner)
        XCTAssertEqual(winner.data, Data(payload[(12 * 1024)...]))
        XCTAssertEqual(r2.requests.first?.range, "bytes=\(12 * 1024)-\(payload.count - 1)")
    }

    // MARK: Pure response validation

    func testValidateResponseRules() {
        func check(
            _ status: Int,
            range: String? = nil,
            etag: String? = nil,
            modified: String? = nil,
            contentLength: Int? = nil,
            offset: Int = 1000,
            sampleSize: Int = 500,
            expectedSize: Int = 5000,
            storedETag: String? = "\"a\"",
            storedModified: String? = nil
        ) -> SourceRace.SampleResponseDecision {
            SourceRace.validateResponse(
                RangeResponseInfo(
                    status: status,
                    contentRange: range,
                    etag: etag,
                    lastModified: modified,
                    contentLength: contentLength
                ),
                offset: offset,
                sampleSize: sampleSize,
                expectedSize: expectedSize,
                storedETag: storedETag,
                storedLastModified: storedModified
            )
        }

        XCTAssertEqual(check(206, range: "bytes 1000-1499/5000", etag: "\"a\""), .allowRange)
        XCTAssertEqual(
            check(206, range: "bytes 1000-1499/5000", etag: "\"b\""),
            .dropSource(reason: "ETag changed", status: 206)
        )
        XCTAssertEqual(
            check(206, range: "bytes 1000-1499/6000", etag: "\"a\""),
            .dropSource(reason: "artifact is 6000 bytes, expected 5000", status: 206)
        )
        XCTAssertEqual(
            check(206, range: "bytes 1000-1200/5000", etag: "\"a\""),
            .dropSource(reason: "server returned range end 1200, expected 1499", status: 206)
        )
        XCTAssertEqual(
            check(200, contentLength: 5000, offset: 0, storedETag: nil),
            .allowFullBodyFromStart
        )
        XCTAssertEqual(
            check(200, contentLength: 5000, offset: 1000),
            .dropSource(reason: "server returned 200 instead of 206 at offset 1000", status: 200)
        )
        XCTAssertEqual(
            check(200, contentLength: 4999, offset: 0, storedETag: nil),
            .dropSource(reason: "artifact is 4999 bytes, expected 5000", status: 200)
        )
        XCTAssertEqual(check(404), .dropSource(reason: "HTTP 404", status: 404))
        XCTAssertEqual(check(403), .dropSource(reason: "HTTP 403", status: 403))
        XCTAssertEqual(check(503), .retryable(status: 503))
    }

    private func sha256Hex(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }
}
