import XCTest
@testable import Boss

final class TokenUsageDriverCoverageTests: XCTestCase {
    /// The wire shape of `coverage`, with `byDriver` left out or set to `json`.
    private func coverage(byDriver json: String?) throws -> UsageCoverage {
        let field = json.map { ", \"by_driver\": \($0)" } ?? ""
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(UsageCoverage.self, from: Data("""
        {"runs_complete": 1, "runs_partial": 0, "runs_total": 1, "runs_unmeasured": 0, "runs_zero": 0\(field)}
        """.utf8))
    }

    func testDriverLimitsCreditBillingAndGapsReadDifferently() throws {
        let drivers = try coverage(byDriver: """
        [{"driver": "grok", "runs_total": 2005, "runs_measured": 2000, "runs_priced": 1999, "runs_unpriced": 1,
          "runs_credit_billed": 0, "runs_unmeasured": 3, "runs_never_launched": 2,
          "classes": [{"class": "input", "measured": 2000, "not_provided": 0, "missing": 3},
                      {"class": "cache_creation", "measured": 0, "not_provided": 2003, "missing": 0},
                      {"class": "cache_read", "measured": 1000, "not_provided": 500, "missing": 1000}],
          "unpriced_causes": [{"cause": "unknown_model", "runs": 1}]},
         {"driver": "kiro", "runs_total": 4, "runs_measured": 0, "runs_priced": 0, "runs_unpriced": 0,
          "runs_credit_billed": 4, "runs_unmeasured": 0, "runs_never_launched": 0, "classes": [], "unpriced_causes": []},
         {"driver": "agy", "runs_total": 1, "runs_measured": 0, "runs_priced": 0, "runs_unpriced": 0,
          "runs_credit_billed": 0, "runs_unmeasured": 1, "runs_never_launched": 0, "classes": [], "unpriced_causes": []}]
        """).byDriver
        XCTAssertEqual(drivers.map(\.driver), ["grok", "kiro", "agy"])

        // 1999 of 2000 must not round up to complete.
        XCTAssertEqual(drivers[0].pricedText, "99.9% (1999/2000)")
        XCTAssertEqual(drivers[0].classText("input"), "99.8%")
        XCTAssertEqual(drivers[0].classText("cache_creation"), "not provided")
        XCTAssertEqual(drivers[0].classText("cache_read"), "50.0% (500 not provided)")
        XCTAssertEqual(drivers[0].classText("output"), "—")
        XCTAssertEqual(drivers[0].unpricedCauses.map(\.runs), [1])

        XCTAssertEqual(drivers[1].pricedText, "credit-billed")
        XCTAssertEqual(drivers[2].pricedText, "unknown")
    }

    private func driverJson(_ driver: String, unpricedModels: String) -> String {
        """
        {"driver": "\(driver)", "runs_total": 9, "runs_measured": 9, "runs_priced": 0, "runs_unpriced": 9,
         "runs_credit_billed": 0, "runs_unmeasured": 0, "runs_never_launched": 0, "classes": [],
         "unpriced_causes": [], "unpriced_models": \(unpricedModels)}
        """
    }

    func testSeveralUnpricedModelsAreEachNamedWithTheirShare() throws {
        let claude = driverJson("claude", unpricedModels: """
        [{"cause": "unknown_model", "model": "claude-next", "runs": 2, "tokens": 900, "token_share": 0.031},
         {"cause": "model_mixed", "model": "<mixed>", "runs": 6, "tokens": 90, "token_share": 0.0031},
         {"cause": "unknown_model", "model": "claude-small", "runs": 410, "tokens": 9, "token_share": 0.0001},
         {"cause": "model_not_recorded", "runs": 1, "tokens": 1}]
        """)
        let lines = TokenUsageUnpricedNotice.lines(try coverage(byDriver: "[\(claude)]").byDriver)
        XCTAssertEqual(lines, [
            "claude: claude-next has no list price — 3.1% of claude tokens (2 runs)",
            "claude: several models in one run — 0.3% of claude tokens (6 runs)",
            "claude: claude-small has no list price — <0.1% of claude tokens (410 runs)",
            "claude: model not recorded (1 run)",
        ])
    }

    func testOneUnpricedModelIsNamedAndPricedDriversAddNothing() throws {
        let claude = driverJson("claude", unpricedModels: """
        [{"cause": "unknown_model", "model": "claude-next", "runs": 1, "tokens": 40, "token_share": 0.04}]
        """)
        let codex = driverJson("codex", unpricedModels: "[]")
        XCTAssertEqual(
            TokenUsageUnpricedNotice.lines(try coverage(byDriver: "[\(claude), \(codex)]").byDriver),
            ["claude: claude-next has no list price — 4.0% of claude tokens (1 run)"]
        )
    }

    func testNothingUnpricedSaysNothing() throws {
        let codex = driverJson("codex", unpricedModels: "[]")
        XCTAssertTrue(TokenUsageUnpricedNotice.lines(try coverage(byDriver: "[\(codex)]").byDriver).isEmpty)
    }

    func testDriverWithEverythingUnpricedReadsAsAllOfItsTokens() throws {
        let grok = driverJson("grok", unpricedModels: """
        [{"cause": "unknown_model", "model": "grok-next", "runs": 9, "tokens": 500, "token_share": 1.0}]
        """)
        XCTAssertEqual(
            TokenUsageUnpricedNotice.lines(try coverage(byDriver: "[\(grok)]").byDriver),
            ["grok: grok-next has no list price — 100.0% of grok tokens (9 runs)"]
        )
    }

    func testTotalThatLeavesUsageOutReadsAsAMinimum() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        var measurement = try decoder.decode(CostMeasurement.self, from: Data("""
        {"total_tokens": 1000, "runs_measured": 2, "runs_total": 2, "runs_unmeasured": 0, "runs_zero": 0, "estimated_usd": 23.6,
         "estimated_usd_partial": true, "unpriced_tokens": 40}
        """.utf8))
        XCTAssertEqual(TokenUsageStageFormatter.usdText(measurement), "≥ est. $23.60 (excl. 4.0%)")
        XCTAssertEqual(
            TokenUsageStageFormatter.usdText(measurement, spelledOut: true),
            "≥ est. $23.60 (excl. 4.0% of tokens)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.usd(measurement: measurement)?.display,
            "≥ est. $23.60 (excl. 4.0% of tokens)"
        )

        measurement.estimatedUsd = nil
        XCTAssertEqual(TokenUsageStageFormatter.usdText(measurement), "not priced (4.0%)")
        XCTAssertEqual(TokenUsageFormatter.usd(measurement: measurement)?.display, "— not priced (4.0% of tokens)")
    }

    func testEngineWithoutDriverCoverageStillDecodes() throws {
        XCTAssertTrue(try coverage(byDriver: nil).byDriver.isEmpty)
    }
}
