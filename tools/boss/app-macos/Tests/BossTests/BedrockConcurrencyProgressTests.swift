import XCTest
@testable import Boss

final class BedrockConcurrencyProgressTests: XCTestCase {
    private func fresh() -> BedrockConcurrencyLimit {
        BedrockConcurrencyLimit(
            limit: 1, maxLimit: 2, occupancy: 1, adaptiveEnabled: true,
            probeActiveSecs: 0, probeAdmittedRequests: 0, probeThrottledAttempts: 0,
            stepUpMinActiveSecs: 1800, stepUpMinAdmittedRequests: 100,
            stepUpMaxThrottledBps: 500, nextLimit: 2
        )
    }

    func testFreshPartialAndMetRequirements() throws {
        var cap = fresh()
        XCTAssertTrue(try XCTUnwrap(cap.progressLine).contains("30 more active minutes and 100 more requests"))
        cap.probeActiveSecs = 1081
        cap.probeAdmittedRequests = 62
        XCTAssertTrue(try XCTUnwrap(cap.progressLine).contains("12 more active minutes and 38 more requests"))
        cap.probeActiveSecs = 1800
        XCTAssertTrue(try XCTUnwrap(cap.progressLine).contains("38 more requests; active time requirement met"))
        cap.probeActiveSecs = 1799
        cap.probeAdmittedRequests = 100
        XCTAssertTrue(try XCTUnwrap(cap.progressLine).contains("1 more active minute; request requirement met"))
        XCTAssertFalse(try XCTUnwrap(cap.progressLine).contains("0 more"))
    }

    func testStrictThrottlingThresholdUsesAdmittedPlusThrottled() throws {
        var cap = fresh()
        cap.probeAdmittedRequests = 95
        for (throttled, restarts) in [(UInt64(4), false), (5, true), (6, true)] {
            cap.probeThrottledAttempts = throttled
            XCTAssertEqual(try XCTUnwrap(cap.progressLine).contains("will restart"), restarts)
        }
        cap.stepUpMaxThrottledBps = 1000
        XCTAssertFalse(try XCTUnwrap(cap.progressLine).contains("will restart"))
        XCTAssertTrue(try XCTUnwrap(cap.progressLine).contains("under 10%"))
        cap.stepUpMinActiveSecs = 600
        cap.stepUpMinAdmittedRequests = 200
        XCTAssertTrue(cap.ruleNote.contains("10 active minutes, 200 admitted requests and under 10%"))
        XCTAssertTrue(cap.ruleNote.contains("Minutes count only while Bedrock is running at its limit"))
    }

    func testMaximumAndAdaptiveOffHideProgress() {
        var cap = fresh()
        cap.limit = 2
        XCTAssertNil(cap.progressLine)
        cap.limit = 1
        cap.adaptiveEnabled = false
        XCTAssertNil(cap.progressLine)
        let state = BedrockWorkersState(
            setting: BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true), concurrency: cap
        )
        XCTAssertFalse(state.notes.contains { $0.contains("Next increase") })
    }

    @MainActor
    func testDecodeProgressAndOlderPayload() throws {
        let decoded = DriverEffectiveRouting.decode(
            from: BedrockConcurrencyComponentScene.payload(state: "partial", now: 1000)
        )
        let cap = try XCTUnwrap(decoded.bedrockConcurrency)
        XCTAssertEqual(cap.probeActiveSecs, 1081)
        XCTAssertEqual(cap.probeAdmittedRequests, 62)
        XCTAssertEqual(cap.probeThrottledAttempts, 1)
        XCTAssertTrue(try XCTUnwrap(cap.progressLine).contains("12 more active minutes and 38 more requests"))
        let older = try XCTUnwrap(BedrockConcurrencyLimit.decode([
            "limit": 1, "max_limit": 2, "occupancy": 1, "adaptive_enabled": true,
        ]))
        XCTAssertNil(older.probeActiveSecs)
        XCTAssertNil(older.progressLine)
        XCTAssertFalse(older.ruleNote.contains("30"))
        let state = BedrockWorkersState(
            setting: BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true), concurrency: cap
        )
        XCTAssertTrue(state.notes.contains(try XCTUnwrap(cap.progressLine)))
    }
}
