import XCTest
@testable import Boss

final class BedrockConcurrencyProgressTests: XCTestCase {
    private func fresh() -> BedrockConcurrencyLimit {
        BedrockConcurrencyLimit(
            limit: 1, maxLimit: 2, occupancy: 1, adaptiveEnabled: true,
            stepUpMinActiveSecs: 1800, stepUpMinAdmittedRequests: 100,
            stepUpMaxThrottledBps: 500, progressLine: "Progress as the engine words it."
        )
    }

    private func notes(_ cap: BedrockConcurrencyLimit) -> [String] {
        BedrockWorkersState(
            setting: BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true), concurrency: cap
        ).notes
    }

    @MainActor
    func testProgressLineMovesFromDriverTrafficToTheQuotaRow() throws {
        let decoded = DriverEffectiveRouting.decode(
            from: BedrockConcurrencyComponentScene.payload(state: "partial", now: 1000)
        )
        let cap = try XCTUnwrap(decoded.bedrockConcurrency)
        let line = try XCTUnwrap(cap.progressLine)
        XCTAssertFalse(notes(cap).contains(line))
        XCTAssertTrue(row(cap).accessibilityValue.contains(line))

        var off = cap
        off.adaptiveEnabled = false
        XCTAssertFalse(row(off).accessibilityValue.contains(line))
    }

    func testThrottleSignalIsCurrentOnlyWhenRecent() {
        let now = Date(timeIntervalSince1970: 100_000)
        var cap = fresh()
        cap.lastSignalEpochS = 1_000
        XCTAssertFalse(cap.isThrottleCurrent(now: now), "an old signal below the maximum is historical")
        cap.maxLimit = 8
        XCTAssertFalse(cap.isThrottleCurrent(now: now), "raising the maximum does not revive a signal")
        cap.limit = cap.maxLimit
        XCTAssertFalse(cap.isThrottleCurrent(now: now))
        cap.lastSignalEpochS = 99_000
        XCTAssertTrue(cap.isThrottleCurrent(now: now))
        cap.lastSignalEpochS = 98_200
        XCTAssertTrue(cap.isThrottleCurrent(now: now))
        cap.lastSignalEpochS = 98_199
        XCTAssertFalse(cap.isThrottleCurrent(now: now))
        cap.lastSignalEpochS = nil
        XCTAssertFalse(cap.isThrottleCurrent(now: now))
    }

    @MainActor
    private func row(_ cap: BedrockConcurrencyLimit) -> DriverQuotaRow {
        DriverQuotaRow(
            entry: DriverQuotaEntry(driver: "bedrock", observedAtEpochS: 1_000, outcome: .notTracked),
            now: Date(timeIntervalSince1970: 1_000), checking: false, bedrockConcurrency: cap)
    }
}
