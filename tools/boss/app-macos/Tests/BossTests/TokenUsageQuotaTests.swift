import XCTest
@testable import Boss

final class TokenUsageQuotaTests: XCTestCase {
    private func bucket(driver: String = "claude", limit: String? = nil, start: Int64 = 0) -> UsageQuotaBucket {
        UsageQuotaBucket(driver: driver, limitId: limit, window: .init(kind: "weekly"), startEpochS: start,
                         usedPercentChange: 2.5, crossedReset: false, hasGap: false, observedSeconds: 900,
                         inputTokens: 100, outputTokens: 20, cacheReadTokens: 300)
    }

    func testSelectionKeepsDriversAndAllowancesSeparateAndFallsBackAfterRangeChange() {
        let weekly = bucket()
        let session = bucket(limit: "session")
        let codex = bucket(driver: "codex")
        let mapper = UsageQuotaMapper(buckets: [weekly, session, codex, bucket(start: 3600)])
        XCTAssertEqual(mapper.selected(session.series), [session])
        XCTAssertEqual(mapper.selected(codex.series), [codex])
        XCTAssertEqual(mapper.selected(nil).map(\.startEpochS), [0, 3600])
        XCTAssertEqual(UsageQuotaMapper(buckets: [weekly]).selected(codex.series), [weekly])
        XCTAssertTrue(UsageQuotaMapper(buckets: []).selected(session.series).isEmpty)
    }

    func testFormatterDistinguishesZeroMissingResetAndGap() {
        var value = bucket()
        XCTAssertEqual(UsageQuotaMapper.change(value), "+2.50 pp")
        value.usedPercentChange = 0
        XCTAssertEqual(UsageQuotaMapper.change(value), "+0.00 pp")
        value.usedPercentChange = nil
        XCTAssertEqual(UsageQuotaMapper.change(value), "Unknown · needs two snapshots")
        value.crossedReset = true
        XCTAssertEqual(UsageQuotaMapper.change(value), "Reset · change unknown")
        value.hasGap = true
        XCTAssertEqual(UsageQuotaMapper.change(value), "Reset · snapshot gap")
        XCTAssertEqual(UsageQuotaMapper.tokens(nil), "unknown")
        XCTAssertEqual(UsageQuotaMapper.tokens(0), "0")
    }

    func testWireDecodingPreservesEngineValuesAndNulls() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = """
        {"driver":"codex","window":{"kind":"other","minutes":300},
         "limit_id":"primary","limit_label":"Session","start_epoch_s":3600,
         "used_percent_change":1.25,"crossed_reset":false,"has_gap":false,
         "observed_seconds":901,"input_tokens":87,"output_tokens":0,
         "cache_creation_tokens":null,"cache_read_tokens":123}
        """
        let value = try decoder.decode(UsageQuotaBucket.self, from: Data(json.utf8))
        XCTAssertEqual(value.label, "codex · Session")
        XCTAssertEqual(value.usedPercentChange, 1.25)
        XCTAssertEqual(value.tokens(.input), 87)
        XCTAssertEqual(value.tokens(.output), 0)
        XCTAssertNil(value.tokens(.cacheWrite))
        XCTAssertEqual(value.tokens(.cacheRead), 123)
    }
}
