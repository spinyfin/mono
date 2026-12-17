import CryptoKit
import XCTest
@testable import UpdateCore

/// End-to-end dual-source update tests exercising `UpdateChecker`, `SourceRace`,
/// `ResumableTransfer`, `UpdateDownloader`, and `UpdateInstaller` against two real
/// local `RangeTestServer` (`FakeReleaseHost`) instances representing R2 and GitHub.
final class DualSourceUpdateTests: XCTestCase {

    private var tempRoot: URL!
    private var updatesDir: URL { tempRoot.appendingPathComponent("Updates", isDirectory: true) }
    private var partialDir: URL { updatesDir.appendingPathComponent("partial", isDirectory: true) }
    private var logDir: URL { UpdateLog.directory(forUpdatesDirectory: updatesDir) }

    override func setUpWithError() throws {
        tempRoot = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent("DualSourceUpdateTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: updatesDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempRoot { try? FileManager.default.removeItem(at: tempRoot) }
    }

    // MARK: Race winner & end-to-end verification

    func testFastR2WinsRaceAndVerifiesWithoutTouchingGitHubSidecar() async throws {
        let payload = ResumableDownloadTests.makePayload(256 * 1024, seed: 61)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-v1\"", chunkDelayMicroseconds: 0)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-v1\"", chunkDelayMicroseconds: 120_000)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let sidecarCalls = CallCounter()
        let downloader = makeDownloader(
            expectedPayload: payload,
            sampleSize: 64 * 1024,
            log: log,
            checksumVerificationEnabled: { false },  // Must NOT disable manifest sha256 check!
            sidecarFetcher: ChecksumSidecarFetcher { _ in
                sidecarCalls.increment()
                throw URLError(.cannotConnectToHost)
            }
        )

        let update = dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        let outcome = await downloader.download(update)

        guard case .ready(let staged) = outcome else {
            return XCTFail("expected .ready, got \(outcome)")
        }
        XCTAssertEqual(staged.version, VersionTuple(major: 1, minor: 0, patch: 28))
        XCTAssertEqual(sidecarCalls.value, 0, "matched dual-source must verify against manifest sha256 without fetching GitHub sidecar")
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)

        // R2 handled both the sample race (0..<64K) and the remainder (64K...).
        XCTAssertEqual(r2.requests.count, 2)
        XCTAssertEqual(r2.requests[0].range, "bytes=0-65535")
        XCTAssertEqual(r2.requests[1].range, "bytes=65536-")
        XCTAssertEqual(r2.requests[1].ifRange, "\"r2-v1\"")

        let records = log.allRecords()
        XCTAssertTrue(records.contains { $0.stage == "download" && $0.event == "race" && $0.detail["winner"] == "r2" })
        let complete = try XCTUnwrap(records.first { $0.stage == "download" && $0.event == "complete" })
        XCTAssertEqual(complete.detail["sourcesUsed"], "r2")
        let checksumOK = try XCTUnwrap(records.first { $0.stage == "verify" && $0.event == "checksum-ok" })
        XCTAssertEqual(checksumOK.detail["checksumSource"], "manifest")
    }

    // MARK: Mid-download stall → re-race → cross-source resume

    func testMidDownloadStallReracesFromSameOffsetAndSwitchesToOtherSource() async throws {
        let payload = ResumableDownloadTests.makePayload(256 * 1024, seed: 62)
        let sha = sha256Hex(payload)
        // R2 wins initial sample (req 0), sends 32 KiB on remainder (req 1) then stalls,
        // and stalls before responding on the second race (req 2).
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-etag\"", chunkDelayMicroseconds: 0)
        r2.setStallsAfter([nil, 32 * 1024])
        r2.setStallBeforeResponse([false, false, true])

        // GitHub is slower in race 1 (req 0), then fast in race 2 (req 1) and remainder (req 2).
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-etag\"")
        github.setChunkDelays([100_000, 0, 0], defaultDelay: 0)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(
            expectedPayload: payload,
            stallTimeout: 1,
            sampleSize: 64 * 1024,
            raceTimeout: 2,
            minimumBytesPerSecond: 1,  // Ensure stall watchdog fires cleanly
            dualSourceMinimumBytesPerSecond: 1,
            log: log
        )

        let outcome = await downloader.download(
            dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        )

        guard case .ready = outcome else {
            return XCTFail("expected .ready after switching from stalled R2 to GitHub, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)

        // Race 2 must have started at the bytes already saved from R2 (> 64 KiB),
        // and GitHub must NEVER have been sent R2's ETag.
        let secondRaceGH = try XCTUnwrap(
            github.requests.first { ($0.rangeStart ?? 0) > 64 * 1024 && $0.rangeEnd != nil },
            "expected GitHub to participate in race 2 at the saved offset"
        )
        XCTAssertNil(secondRaceGH.ifRange, "GitHub had no stored validator yet and must not receive R2's ETag")
        let remainderGH = try XCTUnwrap(
            github.requests.last { ($0.rangeStart ?? 0) > 64 * 1024 && $0.rangeEnd == nil },
            "expected GitHub to serve the remainder after winning race 2"
        )
        XCTAssertEqual(remainderGH.ifRange, "\"gh-etag\"", "GitHub receives its own ETag on follow-up requests")

        let records = log.allRecords()
        let raceWinners = records
            .filter { $0.stage == "download" && $0.event == "race" }
            .compactMap { $0.detail["winner"] }
        XCTAssertEqual(raceWinners, ["r2", "github"])
        let complete = try XCTUnwrap(records.first { $0.stage == "download" && $0.event == "complete" })
        XCTAssertEqual(complete.detail["sourcesUsed"], "r2,github")
    }

    // MARK: Mid-download slow spell → re-race (max 2) → 64 KiB/s floor

    func testSlowSpellTriggersReraceAndSwitchesToFastSource() async throws {
        let payload = ResumableDownloadTests.makePayload(320 * 1024, seed: 63)
        let sha = sha256Hex(payload)
        // R2 wins race 1 (req 0 fast), then slows to ~40 KiB/s on req 1 and subsequent requests.
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2\"")
        r2.setChunkDelays([0, 200_000, 200_000], defaultDelay: 200_000)
        // GitHub loses race 1 (slow on req 0), then is fast on race 2 and remainder.
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"")
        github.setChunkDelays([100_000, 0, 0], defaultDelay: 0)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(
            expectedPayload: payload,
            stallTimeout: 1,
            sampleSize: 64 * 1024,
            raceTimeout: 3,
            dualSourceMinimumBytesPerSecond: 1024 * 1024,
            log: log
        )

        let outcome = await downloader.download(
            dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        )

        guard case .ready = outcome else {
            return XCTFail("expected .ready after slow-spell switch, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)
        let switchRecords = log.allRecords().filter { $0.stage == "download" && $0.event == "source-switch" }
        XCTAssertTrue(switchRecords.contains { $0.detail["reason"] == "slow-connection" && $0.detail["fromSource"] == "r2" })
    }

    func testDualSourceSlowSpellSwitchesAtMostTwiceThenFallsBackTo64KiBFloor() async throws {
        // Both sources run at ~160 KiB/s (8 KiB every 50 ms): below the 1 MiB/s
        // dual-source threshold, but well above the post-switch floor. After 2 slow
        // switches, the threshold drops to the floor and the download finishes cleanly.
        let payload = ResumableDownloadTests.makePayload(640 * 1024, seed: 64)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(
            payload: payload, etag: "\"r2\"", chunkSize: 8 * 1024, chunkDelayMicroseconds: 50_000)
        let github = try FakeReleaseHost(
            payload: payload, etag: "\"gh\"", chunkSize: 8 * 1024, chunkDelayMicroseconds: 70_000)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(
            expectedPayload: payload,
            stallTimeout: 1,
            sampleSize: 32 * 1024,
            raceTimeout: 3,
            minimumBytesPerSecond: 32 * 1024,
            dualSourceMinimumBytesPerSecond: 1024 * 1024,
            maxDualSourceSlowSwitches: 2,
            log: log
        )

        let outcome = await downloader.download(
            dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        )

        guard case .ready = outcome else {
            return XCTFail("expected .ready after 2 slow switches + 64 KiB/s floor, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)

        let slowSwitches = log.allRecords().filter {
            $0.stage == "download" && $0.event == "source-switch" && $0.detail["reason"] == "slow-connection"
        }
        XCTAssertEqual(slowSwitches.count, 2, "must trigger at most 2 dual-source slow-spell re-races")
        let races = log.allRecords().filter { $0.stage == "download" && $0.event == "race" }
        XCTAssertEqual(races.count, 3, "initial race plus at most two slow-spell re-races")
    }

    // MARK: Dropping a broken source mid-download

    func testDropSourceMidDownloadPreservesPartialAndFinishesDirectlyWithoutReracing() async throws {
        let payload = ResumableDownloadTests.makePayload(256 * 1024, seed: 65)
        let sha = sha256Hex(payload)
        // R2 serves the initial 64 KiB sample cleanly, then returns 404 on the remainder.
        let r2Server = try RangeTestServer { request, index in
            if index == 0, let start = request.rangeStart, let end = request.rangeEnd {
                return .init(
                    status: 206,
                    headers: [
                        "ETag": "\"r2\"",
                        "Content-Range": "bytes \(start)-\(end)/\(payload.count)",
                    ],
                    body: Data(payload[start...end]),
                    chunkDelayMicroseconds: 0
                )
            }
            return .init(status: 404, body: Data("gone".utf8))
        }
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"")
        github.setChunkDelays([100_000, 0], defaultDelay: 0)
        defer { r2Server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(
            expectedPayload: payload,
            sampleSize: 64 * 1024,
            log: log
        )

        let r2Asset = ReleaseSourceAsset(source: .r2, assetURL: r2Server.url(), sha256: sha)
        let ghAsset = ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha)
        let update = AvailableUpdate(
            tagName: "boss-v1.0.28",
            version: VersionTuple(major: 1, minor: 0, patch: 28),
            assetURL: r2Server.url(),
            assetSize: payload.count,
            checksumSidecarURL: nil,
            releaseNotes: "",
            sources: [r2Asset, ghAsset],
            verificationSHA256: sha
        )

        let outcome = await downloader.download(update)

        guard case .ready = outcome else {
            return XCTFail("expected .ready on surviving GitHub source, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)

        // R2 got 2 requests (race + 404 remainder) and was dropped; GitHub resumed directly at 65536 without a second race.
        XCTAssertEqual(r2Server.requests.count, 2)
        XCTAssertEqual(github.requests.last?.range, "bytes=65536-")
        XCTAssertEqual(github.requests.filter { $0.rangeStart == 65536 }.count, 1)
        let races = log.allRecords().filter { $0.stage == "download" && $0.event == "race" }
        XCTAssertEqual(races.count, 1, "once only one usable source remains, no further race runs")
        XCTAssertTrue(log.allRecords().contains {
            $0.stage == "download" && $0.event == "source-dropped" && $0.detail["source"] == "r2"
        })
    }

    // MARK: Hash failure → single-source restarts (max 2)

    func testHashFailureRestartsFromSingleSourceAndRecoversFromHealthySource() async throws {
        let payload = ResumableDownloadTests.makePayload(192 * 1024, seed: 66)
        let sha = sha256Hex(payload)
        // R2 is fast but serves corrupt bytes; GitHub is slower but serves valid bytes.
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2\"", chunkDelayMicroseconds: 0)
        r2.corrupt(fromOffset: 100)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"", chunkDelayMicroseconds: 80_000)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(expectedPayload: payload, sampleSize: 64 * 1024, log: log)

        let outcome = await downloader.download(
            dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        )

        guard case .ready = outcome else {
            return XCTFail("expected single-source restart to recover from healthy GitHub, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)

        // Attempt 0 used R2 (failed sha256); restart 1 fetched cleanly from GitHub from byte 0 (no Range).
        XCTAssertNil(github.requests.last?.range, "single-source restart fetches from byte 0 without racing")
        let restarts = log.allRecords().filter { $0.stage == "download" && $0.event == "resumed-file-rejected" }
        XCTAssertEqual(restarts.count, 1)
        XCTAssertEqual(restarts.first?.detail["restartSource"], "github")
    }

    func testCombinedHashFailureTriesFirstSourceThenOtherSourceUpToTwoRestarts() async throws {
        let payload = ResumableDownloadTests.makePayload(192 * 1024, seed: 67)
        let sha = sha256Hex(payload)
        // Attempt 0 combines R2 (corrupt) + GitHub (healthy) by stalling R2 mid-download.
        // Restart 1 tries R2 alone (still corrupt -> fails hash); Restart 2 tries GitHub alone -> succeeds!
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2\"", chunkDelayMicroseconds: 0)
        r2.corrupt(fromOffset: 10)
        r2.setStallsAfter([nil, 16 * 1024])
        r2.setStallBeforeResponse([false, false, true, false])

        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"")
        github.setChunkDelays([100_000, 0, 0, 0], defaultDelay: 0)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(
            expectedPayload: payload,
            stallTimeout: 1,
            sampleSize: 64 * 1024,
            raceTimeout: 2,
            minimumBytesPerSecond: 1,
            dualSourceMinimumBytesPerSecond: 1,
            log: log
        )

        let outcome = await downloader.download(
            dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        )

        guard case .ready = outcome else {
            return XCTFail("expected recovery on second single-source restart, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)

        let restarts = log.allRecords().filter { $0.stage == "download" && $0.event == "resumed-file-rejected" }
        XCTAssertEqual(restarts.map { $0.detail["restartSource"] }, ["r2", "github"])
    }

    func testBothSourcesCorruptStopsAfterTwoSingleSourceRestarts() async throws {
        let payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 68)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2\"", chunkDelayMicroseconds: 0)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"", chunkDelayMicroseconds: 60_000)
        r2.corrupt(fromOffset: 10)
        github.corrupt(fromOffset: 10)
        defer { r2.server.stop(); github.server.stop() }

        let log = UpdateLog(directory: logDir)
        let downloader = makeDownloader(expectedPayload: payload, sampleSize: 64 * 1024, log: log)

        let outcome = await downloader.download(
            dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        )

        guard case .failed(let reason) = outcome else {
            return XCTFail("expected .failed when both sources are corrupt, got \(outcome)")
        }
        XCTAssertTrue(reason.contains("checksum mismatch"), reason)
        let restarts = log.allRecords().filter { $0.stage == "download" && $0.event == "resumed-file-rejected" }
        XCTAssertEqual(restarts.count, 2, "limit of two single-source restarts")
        XCTAssertFalse(FileManager.default.fileExists(atPath: updatesDir.appendingPathComponent("1.0.28").path))
        XCTAssertEqual((try? FileManager.default.contentsOfDirectory(atPath: partialDir.path)) ?? [], [])
    }

    // MARK: Shared retry budget & cross-source resume across attempts

    func testSharedRetryLimitsCountAcrossBothSourcesAndResumeAcrossAttemptsOnOtherSource() async throws {
        let payload = ResumableDownloadTests.makePayload(192 * 1024, seed: 69)
        let sha = sha256Hex(payload)
        // Attempt 1: R2 delivers 64 KiB sample, then both R2 and GitHub return 503.
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"", chunkDelayMicroseconds: 80_000)
        // R2 serves race 1, then fails all subsequent requests with 503.
        let r2Server = try RangeTestServer { request, index in
            if index == 0, let start = request.rangeStart, let end = request.rangeEnd {
                return .init(
                    status: 206,
                    headers: ["ETag": "\"r2\"", "Content-Range": "bytes \(start)-\(end)/\(payload.count)"],
                    body: Data(payload[start...end]),
                    chunkDelayMicroseconds: 0
                )
            }
            return .init(status: 503, body: Data("unavailable".utf8))
        }
        github.failRequests(withStatus: 503, times: 10)
        defer { r2Server.stop(); github.server.stop() }

        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 2, maxTotalRetries: 10, jitterFraction: 0)
        let downloader = makeDownloader(
            expectedPayload: payload,
            policy: policy,
            sampleSize: 64 * 1024
        )
        let r2Asset = ReleaseSourceAsset(source: .r2, assetURL: r2Server.url(), sha256: sha)
        let ghAsset = ReleaseSourceAsset(source: .github, assetURL: github.url, sha256: sha)
        let update = AvailableUpdate(
            tagName: "boss-v1.0.28",
            version: VersionTuple(major: 1, minor: 0, patch: 28),
            assetURL: r2Server.url(),
            assetSize: payload.count,
            checksumSidecarURL: nil,
            releaseNotes: "",
            sources: [r2Asset, ghAsset],
            verificationSHA256: sha
        )

        let first = await downloader.download(update)
        guard case .failed(let reason) = first else {
            return XCTFail("expected retry exhaustion across both sources, got \(first)")
        }
        XCTAssertTrue(reason.contains("is saved"), reason)
        let savedData = try Data(contentsOf: partialDir.appendingPathComponent("1.0.28.part"))
        XCTAssertEqual(savedData, payload.prefix(64 * 1024))

        // Attempt 2: GitHub recovers while R2 stays 503 — GitHub resumes the partial saved from R2!
        github.failRequests(withStatus: 503, times: 0)
        let ghBefore = github.requests.count
        let second = await downloader.download(update)
        guard case .ready = second else {
            return XCTFail("expected cross-source resume on Attempt 2, got \(second)")
        }
        let resumedReq = github.requests[ghBefore]
        XCTAssertEqual(resumedReq.rangeStart, 64 * 1024, "GitHub continues from exact bytes R2 saved")
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)
    }

    // MARK: Full pipeline: checker → downloader (R2-only with GitHub dead, and mismatch)

    func testEndToEndR2OnlyWorksWhenGitHubIsUnreachable() async throws {
        let payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 70)
        let sha = sha256Hex(payload)
        let prefix = String(sha.prefix(16))
        let zipKey = "boss/v1.0.28/\(prefix)/Boss-1.0.28.zip"
        let shaKey = "\(zipKey).sha256"

        let r2Server = try RangeTestServer { request, _ in
            if request.path == "/boss/latest.json" {
                let manifest: [String: Any] = [
                    "schema_version": 1,
                    "product": "boss",
                    "generated_at": "2026-12-16T00:00:00Z",
                    "releases": [[
                        "version": "1.0.28",
                        "tag": "boss-v1.0.28",
                        "commit": String(repeating: "b", count: 40),
                        "published_at": "2026-12-16T00:00:00Z",
                        "zip_key": zipKey,
                        "sha256_key": shaKey,
                        "size": payload.count,
                        "sha256": sha,
                        "notes_url": "https://github.com/spinyfin/mono/releases/tag/boss-v1.0.28",
                        "notes": "Shipped on R2 while GitHub is down",
                    ]],
                ]
                let data = (try? JSONSerialization.data(withJSONObject: manifest)) ?? Data()
                return .init(status: 200, headers: ["Content-Type": "application/json"], body: data, chunkDelayMicroseconds: 0)
            }
            if request.path == "/\(zipKey)" {
                return .init(status: 200, headers: ["ETag": "\"r2-zip\""], body: payload, chunkDelayMicroseconds: 0)
            }
            return .init(status: 404, body: Data("not found".utf8))
        }
        defer { r2Server.stop() }

        let baseURL = URL(string: "http://127.0.0.1:\(r2Server.port)")!
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            githubFetcher: HTTPFetcher { _ in throw URLError(.cannotConnectToHost) },
            manifestFetcher: .live,
            sidecarFetcher: ChecksumSidecarFetcher { _ in throw URLError(.cannotConnectToHost) },
            r2BaseURL: baseURL,
            enabledSources: { [.r2, .github] },
            secondSourceWait: 1,
            retryBackoff: []
        )

        let checkResult = await checker.checkForUpdates()
        guard case .available(let available) = checkResult else {
            return XCTFail("expected R2 discovery to succeed with GitHub down, got \(checkResult)")
        }
        XCTAssertEqual(available.sources.map(\.source), [.r2])
        XCTAssertEqual(available.verificationSHA256, sha)

        let downloader = makeDownloader(
            expectedPayload: payload,
            checksumVerificationEnabled: { false },
            sidecarFetcher: ChecksumSidecarFetcher { _ in throw URLError(.cannotConnectToHost) }
        )
        let stageResult = await downloader.download(available)
        guard case .ready(let staged) = stageResult else {
            return XCTFail("expected R2-only download and verification to succeed, got \(stageResult)")
        }
        XCTAssertEqual(staged.version, VersionTuple(major: 1, minor: 0, patch: 28))
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)
    }

    func testEndToEndSourceMismatchSelectsR2OnlyAndNeverHitsGitHubForDownload() async throws {
        let r2Payload = ResumableDownloadTests.makePayload(128 * 1024, seed: 71)
        let r2SHA = sha256Hex(r2Payload)
        let ghPayload = ResumableDownloadTests.makePayload(128 * 1024, seed: 72)
        let ghSHA = sha256Hex(ghPayload)

        let prefix = String(r2SHA.prefix(16))
        let zipKey = "boss/v1.0.28/\(prefix)/Boss-1.0.28.zip"
        let shaKey = "\(zipKey).sha256"

        let r2Server = try RangeTestServer { request, _ in
            if request.path == "/boss/latest.json" {
                let manifest: [String: Any] = [
                    "schema_version": 1,
                    "product": "boss",
                    "generated_at": "2026-12-16T00:00:00Z",
                    "releases": [[
                        "version": "1.0.28",
                        "tag": "boss-v1.0.28",
                        "commit": String(repeating: "c", count: 40),
                        "published_at": "2026-12-16T00:00:00Z",
                        "zip_key": zipKey,
                        "sha256_key": shaKey,
                        "size": r2Payload.count,
                        "sha256": r2SHA,
                        "notes_url": "https://github.com/spinyfin/mono/releases/tag/boss-v1.0.28",
                        "notes": "R2 release",
                    ]],
                ]
                return .init(status: 200, body: (try? JSONSerialization.data(withJSONObject: manifest)) ?? Data(), chunkDelayMicroseconds: 0)
            }
            return .init(status: 200, headers: ["ETag": "\"r2\""], body: r2Payload, chunkDelayMicroseconds: 0)
        }
        let githubHost = try FakeReleaseHost(payload: ghPayload, etag: "\"gh\"")
        defer { r2Server.stop(); githubHost.server.stop() }

        let log = UpdateLog(directory: logDir)
        let ghReleases: [[String: Any]] = [[
            "tag_name": "boss-v1.0.28",
            "draft": false,
            "prerelease": false,
            "body": "GitHub release",
            "assets": [[
                "name": "Boss-1.0.28.zip",
                "size": ghPayload.count,
                "browser_download_url": githubHost.url.absoluteString,
                "digest": "sha256:\(ghSHA)",
            ]],
        ]]
        let ghJSON = try JSONSerialization.data(withJSONObject: ghReleases)
        let checker = UpdateChecker(
            currentVersionString: "1.0.27",
            fullVersionString: "1.0.27",
            githubFetcher: HTTPFetcher { req in
                let response = HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
                return (ghJSON, response)
            },
            manifestFetcher: .live,
            r2BaseURL: URL(string: "http://127.0.0.1:\(r2Server.port)")!,
            enabledSources: { [.r2, .github] },
            retryBackoff: [],
            log: log
        )

        let checkResult = await checker.checkForUpdates()
        guard case .available(let available) = checkResult else {
            return XCTFail("expected .available, got \(checkResult)")
        }
        XCTAssertEqual(available.sources.map(\.source), [.r2])
        XCTAssertNotNil(available.sourceMismatch)
        XCTAssertTrue(log.allRecords().contains { $0.stage == "check" && $0.event == "source_mismatch" })

        let downloader = makeDownloader(expectedPayload: r2Payload, log: log)
        let outcome = await downloader.download(available)
        guard case .ready = outcome else {
            return XCTFail("expected R2-only download to succeed, got \(outcome)")
        }
        XCTAssertTrue(githubHost.requests.isEmpty, "mismatched GitHub source must never be contacted during download")
    }

    // MARK: Recovering from per-source failures

    func testSavedPartialRejectedByEverySourceRestartsFromZero() async throws {
        let payload = ResumableDownloadTests.makePayload(192 * 1024, seed: 73)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-v2\"", honorsIfRange: false)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-v2\"", honorsIfRange: false)
        defer { r2.server.stop(); github.server.stop() }
        let update = dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        try savePartial(payload.prefix(64 * 1024), for: update, etags: [.r2: "\"r2-v1\"", .github: "\"gh-v1\""])

        let outcome = await makeDownloader(expectedPayload: payload).download(update)

        guard case .ready = outcome else {
            return XCTFail("expected a restart from zero to succeed, got \(outcome)")
        }
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)
        XCTAssertTrue((r2.requests + github.requests).contains { $0.rangeStart == 0 })
    }

    func testRestartLimitReportsWhatChangedRatherThanAnHTTPStatus() async throws {
        let payload = ResumableDownloadTests.makePayload(192 * 1024, seed: 74)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2-v2\"", honorsIfRange: false)
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh-v2\"", honorsIfRange: false)
        defer { r2.server.stop(); github.server.stop() }
        let update = dualUpdate(version: "1.0.28", r2: r2, github: github, size: payload.count, sha256: sha)
        try savePartial(payload.prefix(64 * 1024), for: update, etags: [.r2: "\"r2-v1\"", .github: "\"gh-v1\""])
        let downloader = makeDownloader(
            expectedPayload: payload,
            policy: DownloadRetryPolicy(maxRestarts: 0, jitterFraction: 0)
        )

        let outcome = await downloader.download(update)

        guard case .failed(let reason) = outcome else {
            return XCTFail("expected .failed with no restarts allowed, got \(outcome)")
        }
        XCTAssertTrue(reason.contains("ETag changed"), reason)
    }

    func testNonRetryableTransportErrorOnWinnerContinuesOnOtherSource() async throws {
        let payload = ResumableDownloadTests.makePayload(256 * 1024, seed: 75)
        let sha = sha256Hex(payload)
        // R2 serves the sample, then redirects in a loop (URLError.httpTooManyRedirects).
        let r2Server = try RangeTestServer { request, _ in
            if let start = request.rangeStart, let end = request.rangeEnd {
                return .init(
                    status: 206,
                    headers: ["ETag": "\"r2\"", "Content-Range": "bytes \(start)-\(end)/\(payload.count)"],
                    body: Data(payload[start...end]),
                    chunkDelayMicroseconds: 0
                )
            }
            return .init(status: 302, headers: ["Location": request.path])
        }
        let github = try FakeReleaseHost(payload: payload, etag: "\"gh\"", chunkDelayMicroseconds: 100_000)
        defer { r2Server.stop(); github.server.stop() }
        let log = UpdateLog(directory: logDir)

        let outcome = await makeDownloader(expectedPayload: payload, log: log)
            .download(dualUpdate(version: "1.0.28", r2URL: r2Server.url(), github: github, size: payload.count, sha256: sha))

        guard case .ready = outcome else {
            return XCTFail("expected GitHub to finish the download, got \(outcome)")
        }
        XCTAssertEqual(github.requests.last?.range, "bytes=65536-")
        XCTAssertTrue(log.allRecords().contains {
            $0.stage == "download" && $0.event == "source-dropped" && $0.detail["source"] == "r2"
        })
    }

    func testSingleSourceRestartThatFailsInTransferKeepsItsPartial() async throws {
        let payload = ResumableDownloadTests.makePayload(192 * 1024, seed: 76)
        let sha = sha256Hex(payload)
        let r2 = try FakeReleaseHost(payload: payload, etag: "\"r2\"", chunkDelayMicroseconds: 0)
        r2.corrupt(fromOffset: 100)
        // GitHub loses the race. The restart from zero drops part-way, then gets 503s.
        let githubServer = try RangeTestServer { request, _ in
            if request.range == nil {
                return .init(status: 200, body: payload, dropAfter: 32 * 1024)
            }
            return .init(status: 503, chunkDelayMicroseconds: 100_000)
        }
        defer { r2.server.stop(); githubServer.stop() }
        let downloader = makeDownloader(
            expectedPayload: payload,
            policy: DownloadRetryPolicy(maxConsecutiveFailures: 2, jitterFraction: 0)
        )
        let update = dualUpdate(
            version: "1.0.28", r2URL: r2.url, githubURL: githubServer.url(), size: payload.count, sha256: sha)

        let outcome = await downloader.download(update)

        guard case .failed(let reason) = outcome else {
            return XCTFail("expected the restart's transfer failure, got \(outcome)")
        }
        XCTAssertTrue(reason.contains("is saved"), reason)
        let saved = try Data(contentsOf: partialDir.appendingPathComponent("1.0.28.part"))
        XCTAssertFalse(saved.isEmpty)
        XCTAssertEqual(saved, payload.prefix(saved.count))
    }

    // MARK: Helpers

    private func savePartial(_ data: Data, for update: AvailableUpdate, etags: [UpdateSource: String]) throws {
        let store = PartialDownloadStore(directory: partialDir)
        let request = AssetDownloadRequest(
            url: update.assetURL,
            version: update.version.description,
            expectedSize: update.assetSize,
            sources: update.sources,
            expectedSHA256: update.verificationSHA256
        )
        _ = try store.prepare(for: request)
        try store.appendSample(data, at: 0, for: request)
        for (source, etag) in etags {
            store.recordValidators(etag: etag, lastModified: nil, for: request, source: source)
        }
    }

    private func dualUpdate(
        version: String,
        r2: FakeReleaseHost,
        github: FakeReleaseHost,
        size: Int,
        sha256: String
    ) -> AvailableUpdate {
        dualUpdate(version: version, r2URL: r2.url, githubURL: github.url, size: size, sha256: sha256)
    }

    private func dualUpdate(
        version: String,
        r2URL: URL,
        github: FakeReleaseHost,
        size: Int,
        sha256: String
    ) -> AvailableUpdate {
        dualUpdate(version: version, r2URL: r2URL, githubURL: github.url, size: size, sha256: sha256)
    }

    private func dualUpdate(
        version: String,
        r2URL: URL,
        githubURL: URL,
        size: Int,
        sha256: String
    ) -> AvailableUpdate {
        AvailableUpdate(
            tagName: "boss-v\(version)",
            version: VersionTuple.parse(version)!,
            assetURL: r2URL,
            assetSize: size,
            checksumSidecarURL: githubURL.appendingPathExtension("sha256"),
            releaseNotes: "",
            sources: [
                ReleaseSourceAsset(source: .r2, assetURL: r2URL, checksumSidecarURL: r2URL.appendingPathExtension("sha256"), sha256: sha256),
                ReleaseSourceAsset(source: .github, assetURL: githubURL, checksumSidecarURL: githubURL.appendingPathExtension("sha256"), sha256: sha256),
            ],
            verificationSHA256: sha256
        )
    }

    private func makeDownloader(
        expectedPayload: Data,
        policy: DownloadRetryPolicy = DownloadRetryPolicy(jitterFraction: 0),
        stallTimeout: TimeInterval = 5,
        sampleSize: Int = 64 * 1024,
        raceTimeout: TimeInterval = 5,
        minimumBytesPerSecond: Double = 64 * 1024,
        dualSourceMinimumBytesPerSecond: Double = ResumableTransfer.defaultDualSourceMinimumBytesPerSecond,
        maxDualSourceSlowSwitches: Int = ResumableTransfer.defaultMaxDualSourceSlowSwitches,
        log: UpdateLog? = nil,
        checksumVerificationEnabled: @escaping @Sendable () -> Bool = { true },
        sidecarFetcher: ChecksumSidecarFetcher = ChecksumSidecarFetcher { _ in
            throw URLError(.cannotConnectToHost)
        }
    ) -> UpdateDownloader {
        UpdateDownloader(
            updatesDirectory: updatesDir,
            currentVersion: VersionTuple(major: 1, minor: 0, patch: 27),
            runningTeamID: "TEAM123",
            assetDownloader: .resumable(
                partialDirectory: partialDir,
                policy: policy,
                stallTimeout: stallTimeout,
                minimumBytesPerSecond: minimumBytesPerSecond,
                dualSourceMinimumBytesPerSecond: dualSourceMinimumBytesPerSecond,
                maxDualSourceSlowSwitches: maxDualSourceSlowSwitches,
                sampleSize: sampleSize,
                raceTimeout: raceTimeout,
                log: log,
                sleep: { _ in }
            ),
            bundleOps: BundleOperations(
                extract: { zip, dest in
                    let data = try Data(contentsOf: zip)
                    guard data == expectedPayload else {
                        throw BundleOperationError(tool: "ditto", status: 1, message: "corrupt zip")
                    }
                    let bundle = dest.appendingPathComponent("Boss.app", isDirectory: true)
                    try FileManager.default.createDirectory(
                        at: bundle.appendingPathComponent("Contents"), withIntermediateDirectories: true)
                },
                verifyCodeSignature: { _ in },
                readTeamID: { _ in "TEAM123" },
                stripQuarantine: { _ in }
            ),
            checksumSidecarFetcher: sidecarFetcher,
            checksumVerificationEnabled: checksumVerificationEnabled,
            log: log
        )
    }

    private func sha256Hex(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }
}

private final class CallCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int { lock.lock(); defer { lock.unlock() }; return count }
    func increment() { lock.lock(); count += 1; lock.unlock() }
}
