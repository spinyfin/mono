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

    func testRuleNoteUsesConfiguredThresholds() {
        var cap = fresh()
        cap.stepUpMinActiveSecs = 600
        cap.stepUpMinAdmittedRequests = 200
        cap.stepUpMaxThrottledBps = 1000
        XCTAssertTrue(cap.ruleNote.contains("10 active minutes, 200 admitted requests and under 10%"))
    }

    func testAdaptiveOffHidesProgress() {
        var cap = fresh()
        cap.adaptiveEnabled = false
        XCTAssertFalse(notes(cap).contains("Progress as the engine words it."))
    }

    @MainActor
    func testEngineProgressLineIsShownVerbatim() throws {
        let decoded = DriverEffectiveRouting.decode(
            from: BedrockConcurrencyComponentScene.payload(state: "partial", now: 1000)
        )
        let cap = try XCTUnwrap(decoded.bedrockConcurrency)
        let line = try XCTUnwrap(cap.progressLine)
        XCTAssertTrue(notes(cap).contains(line))
        let older = try XCTUnwrap(BedrockConcurrencyLimit.decode([
            "limit": 1, "max_limit": 2, "occupancy": 1, "adaptive_enabled": true,
        ]))
        XCTAssertNil(older.progressLine)
        XCTAssertFalse(older.ruleNote.contains("30"))
    }
}
