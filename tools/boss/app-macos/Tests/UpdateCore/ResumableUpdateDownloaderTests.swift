import XCTest
@testable import UpdateCore

/// `UpdateDownloader` driving the real resumable transfer against a loopback host:
/// what happens to the staged update when the connection drops, the retry budget
/// runs out, or a resumed file turns out to be corrupt.
final class ResumableUpdateDownloaderTests: XCTestCase {

    private var tempRoot: URL!
    private var updatesDir: URL { tempRoot.appendingPathComponent("Updates", isDirectory: true) }
    private var partialDir: URL { updatesDir.appendingPathComponent("partial", isDirectory: true) }

    override func setUpWithError() throws {
        tempRoot = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        ).appendingPathComponent("ResumableUpdateDownloaderTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempRoot, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempRoot { try? FileManager.default.removeItem(at: tempRoot) }
    }

    func testDropMidDownloadStillStagesTheVerifiedBundle() async throws {
        let payload = ResumableDownloadTests.makePayload(150_000, seed: 20)
        let host = try FakeReleaseHost(payload: payload, drops: [50_000])
        defer { host.server.stop() }
        let extracted = ExtractLog()
        let downloader = makeDownloader(payload: payload, extracted: extracted)

        let outcome = await downloader.download(update(for: host, payload))

        guard case .ready = outcome else { return XCTFail("expected .ready, got \(outcome)") }
        XCTAssertEqual(extracted.zips, [payload], "the verified file is the whole artifact")
        XCTAssertEqual(host.requests.count, 2)
        XCTAssertNotNil(host.requests.last?.rangeStart)
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)
        XCTAssertEqual(partialFiles(), [], "a staged version leaves no partial behind")
    }

    func testRetryLimitFailsClearlyAndNextCheckResumes() async throws {
        let payload = ResumableDownloadTests.makePayload(150_000, seed: 21)
        let host = try FakeReleaseHost(payload: payload, drops: [45_000] + Array(repeating: 0, count: 10))
        defer { host.server.stop() }
        let extracted = ExtractLog()
        let policy = DownloadRetryPolicy(maxConsecutiveFailures: 1, jitterFraction: 0)
        let downloader = makeDownloader(payload: payload, policy: policy, extracted: extracted)
        let update = update(for: host, payload)

        let first = await downloader.download(update)

        guard case .failed(let reason) = first else { return XCTFail("expected .failed, got \(first)") }
        XCTAssertTrue(reason.hasPrefix("download failed: "), reason)
        XCTAssertTrue(reason.contains("% is saved"), reason)
        XCTAssertTrue(reason.contains("resume the next time you check for updates"), reason)
        XCTAssertFalse(FileManager.default.fileExists(atPath: updatesDir.appendingPathComponent("1.0.28").path))
        XCTAssertEqual(partialFiles(), ["1.0.28.json", "1.0.28.part"], "the partial survives for the next attempt")
        XCTAssertTrue(extracted.zips.isEmpty, "an incomplete file is never handed to verification")

        // The user checks again (or relaunches): the same partial is continued.
        let saved = try Data(contentsOf: partialDir.appendingPathComponent("1.0.28.part")).count
        XCTAssertGreaterThan(saved, 0)
        host.setDrops([])
        let before = host.requests.count
        let second = await downloader.download(update)

        guard case .ready = second else { return XCTFail("expected .ready, got \(second)") }
        XCTAssertEqual(host.requests.count, before + 1)
        XCTAssertEqual(host.requests.last?.rangeStart, saved, "continues exactly where the saved bytes end")
        XCTAssertEqual(extracted.zips, [payload])
    }

    func testResumedFileThatFailsVerificationIsDeletedAndRefetchedFromZero() async throws {
        let payload = ResumableDownloadTests.makePayload(150_000, seed: 22)
        let host = try FakeReleaseHost(payload: payload, drops: [60_000])
        defer { host.server.stop() }
        // The resumed tail arrives damaged; a clean full fetch is fine.
        host.corruptWhenRanged(fromOffset: 60_000)
        let extracted = ExtractLog()
        let downloader = makeDownloader(payload: payload, extracted: extracted)

        let outcome = await downloader.download(update(for: host, payload))

        guard case .ready = outcome else { return XCTFail("expected .ready, got \(outcome)") }
        let requests = host.requests
        guard requests.count == 3 else { return XCTFail("expected drop, damaged resume, clean fetch; got \(requests)") }
        XCTAssertNotNil(requests[1].rangeStart)
        XCTAssertNil(requests[2].range, "the restart does not reuse any of the damaged bytes")
        XCTAssertEqual(extracted.zips.count, 2, "the damaged file was verified (and rejected) before the restart")
        XCTAssertNotEqual(extracted.zips[0], payload)
        XCTAssertEqual(extracted.zips[1], payload)
        XCTAssertEqual(try Data(contentsOf: updatesDir.appendingPathComponent("1.0.28/Boss-1.0.28.zip")), payload)
        XCTAssertEqual(partialFiles(), [])
    }

    func testFileThatKeepsFailingVerificationIsNeverStaged() async throws {
        let payload = ResumableDownloadTests.makePayload(150_000, seed: 23)
        let host = try FakeReleaseHost(payload: payload, drops: [60_000])
        defer { host.server.stop() }
        host.corrupt(fromOffset: 60_000)  // every response is damaged, resumed or not
        let extracted = ExtractLog()
        let downloader = makeDownloader(payload: payload, extracted: extracted)

        let outcome = await downloader.download(update(for: host, payload))

        guard case .failed(let reason) = outcome else { return XCTFail("expected .failed, got \(outcome)") }
        XCTAssertTrue(reason.contains("extraction failed"), reason)
        XCTAssertEqual(host.requests.count, 3, "exactly one restart from zero, then stop")
        XCTAssertFalse(FileManager.default.fileExists(atPath: updatesDir.appendingPathComponent("1.0.28").path),
                       "a file that fails verification is never promoted")
        XCTAssertEqual(partialFiles(), [], "and none of its bytes are kept for a later resume")
    }

    func testCorruptFileThatWasNotResumedIsNotRetried() async throws {
        let payload = ResumableDownloadTests.makePayload(100_000, seed: 24)
        let host = try FakeReleaseHost(payload: payload)
        defer { host.server.stop() }
        host.corrupt(fromOffset: 10)
        let downloader = makeDownloader(payload: payload, extracted: ExtractLog())

        let outcome = await downloader.download(update(for: host, payload))

        guard case .failed = outcome else { return XCTFail("expected .failed, got \(outcome)") }
        XCTAssertEqual(host.requests.count, 1, "a from-scratch download that fails verification is just a failure")
    }

    func testCleanupKeepsOnlyPartialsForVersionsNewerThanTheRunningApp() async throws {
        let store = PartialDownloadStore(directory: partialDir)
        for version in ["1.0.20", "1.0.27", "1.0.30"] {
            try store.reset(AssetDownloadRequest(
                url: URL(string: "https://example.invalid/\(version).zip")!, version: version, expectedSize: 10))
        }
        let downloader = makeDownloader(payload: Data(), extracted: ExtractLog())

        await downloader.cleanup()

        XCTAssertEqual(partialFiles(), ["1.0.30.json", "1.0.30.part"])
    }

    // MARK: Helpers

    private func partialFiles() -> [String] {
        ((try? FileManager.default.contentsOfDirectory(atPath: partialDir.path)) ?? []).sorted()
    }

    private func update(for host: FakeReleaseHost, _ payload: Data) -> AvailableUpdate {
        AvailableUpdate(
            tagName: "boss-v1.0.28", version: VersionTuple.parse("1.0.28")!, assetURL: host.url,
            assetSize: payload.count, releaseNotes: "")
    }

    /// An `UpdateDownloader` over the real resumable transfer; extraction "succeeds"
    /// only when the zip is byte-identical to `payload` (standing in for `ditto`
    /// rejecting a damaged archive), recording every zip it was shown.
    private func makeDownloader(
        payload: Data,
        policy: DownloadRetryPolicy = DownloadRetryPolicy(jitterFraction: 0),
        extracted: ExtractLog
    ) -> UpdateDownloader {
        UpdateDownloader(
            updatesDirectory: updatesDir,
            currentVersion: VersionTuple.parse("1.0.27")!,
            runningTeamID: nil,
            assetDownloader: .resumable(
                partialDirectory: partialDir, policy: policy, stallTimeout: 10, sleep: { _ in }),
            bundleOps: BundleOperations(
                extract: { zip, dest in
                    let data = try Data(contentsOf: zip)
                    extracted.record(data)
                    guard data == payload else {
                        throw BundleOperationError(tool: "ditto", status: 1, message: "damaged archive")
                    }
                    let bundle = dest.appendingPathComponent("Boss.app")
                    try FileManager.default.createDirectory(
                        at: bundle.appendingPathComponent("Contents"), withIntermediateDirectories: true)
                },
                verifyCodeSignature: { _ in },
                readTeamID: { _ in nil },
                stripQuarantine: { _ in }))
    }
}

private final class ExtractLog: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [Data] = []
    var zips: [Data] { lock.lock(); defer { lock.unlock() }; return storage }
    func record(_ zip: Data) { lock.lock(); storage.append(zip); lock.unlock() }
}
