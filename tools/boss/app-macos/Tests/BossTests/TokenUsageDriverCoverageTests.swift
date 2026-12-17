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

    func testEngineWithoutDriverCoverageStillDecodes() throws {
        XCTAssertTrue(try coverage(byDriver: nil).byDriver.isEmpty)
    }
}
