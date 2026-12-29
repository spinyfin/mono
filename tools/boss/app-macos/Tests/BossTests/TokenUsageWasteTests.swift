import XCTest
@testable import Boss

final class TokenUsageWasteTests: XCTestCase {
    func testParsesTheWasteBreakdownOnTheStageReply() throws {
        let measurement: [String: Any] = [
            "runs_measured": 2, "runs_total": 2, "runs_unmeasured": 0, "runs_zero": 0,
            "total_tokens": 400,
        ]
        let json: [String: Any] = [
            "capture_start_epoch_s": 100,
            "coverage": [
                "runs_complete": 2, "runs_partial": 0, "runs_total": 2,
                "runs_unmeasured": 0, "runs_zero": 0,
            ],
            "generated_at_epoch_s": 300,
            "overall": measurement,
            "since_epoch_s": 200,
            "spans_capture_boundary": false,
            "truncated": false,
            "until_epoch_s": 300,
            "pricing_gaps": [],
            "stages": [],
            "buckets": [],
            "waste": [
                "total": measurement,
                "share_of_total_tokens": 1.0,
                "notes": [["code": "pr_outcome_unavailable", "detail": "No PR outcomes."]],
                "categories": [[
                    "id": "failed_executions", "label": "Failed", "note": "Upper bound.",
                    "soft": false, "measurement": measurement, "share_of_total_tokens": 1.0,
                    "end_reasons": [["value": "failed:x", "label": "failed: x", "measurement": measurement]],
                    "items": [
                        [
                            "task_id": "a", "product_id": "p", "short_id": 7, "name": "Live card",
                            "deleted": false, "measurement": measurement,
                        ],
                        [
                            "task_id": "b", "product_id": "p", "short_id": 8, "name": "Gone card",
                            "deleted": true, "measurement": measurement,
                        ],
                    ],
                    "items_total": 3,
                ]],
            ],
        ]

        let report = try XCTUnwrap(TokenUsageStageBreakdownReport.parse(json))
        let category = try XCTUnwrap(report.waste?.categories.first)

        XCTAssertEqual(category.endReasons.map(\.value), ["failed:x"])
        XCTAssertEqual(category.itemsTotal, 3)
        XCTAssertEqual(report.waste?.notes.map(\.code), ["pr_outcome_unavailable"])
        XCTAssertEqual(category.items[0].cardTarget?.taskId, "a")
        XCTAssertEqual(category.items[0].cardTarget?.productId, "p")
        XCTAssertNil(category.items[1].cardTarget, "a deleted card cannot be opened")
    }

    func testNoRunsReadsAsZeroButUnmeasuredRunsStayUnknown() {
        let none = TokenUsageByStageFixtures.measurement(tokens: 0, runs: 0)
        let unmeasured = TokenUsageByStageFixtures.measurement(tokens: 0, runs: 0, unmeasured: 2)

        XCTAssertEqual(TokenUsageWasteFormatter.tokensText(none), "0")
        XCTAssertEqual(TokenUsageWasteFormatter.tokensText(unmeasured), "—")
    }

    func testExclusionsNoteReflectsCreditDerivedUsd() {
        let coverage = UsageCoverage(
            runsComplete: 10, runsPartial: 0, runsTotal: 14,
            runsUnmeasured: 2, runsZero: 0, byCaveat: [], notes: [],
            runsPriceable: 10, runsExcludedCreditBilled: 2
        )
        XCTAssertEqual(
            TokenUsageWasteFormatter.exclusions(coverage),
            "Left out of tokens, shares and USD, though counted under Runs: unmeasured runs (no recorded tokens): 2; credit-billed (Kiro) runs: 2."
        )
        XCTAssertEqual(
            TokenUsageWasteFormatter.exclusions(coverage, creditDerivedUsd: true),
            "Left out of tokens and shares, though counted under Runs: unmeasured runs (no recorded tokens): 2 (also left out of USD); credit-billed (Kiro) runs: 2 (excluded from tokens and shares). Kiro runs with recorded credits are included in dollars as a derived value; runs without recorded credits are not priced."
        )
    }
}
