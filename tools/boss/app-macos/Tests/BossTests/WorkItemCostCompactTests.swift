import XCTest
@testable import Boss

final class WorkItemCostCompactTests: XCTestCase {
    private func measurement(_ total: Int64) -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [], tokensPartial: true, containsGross: false, agentActiveMs: 1000,
            cacheCreationTokens: nil, cacheReadTokens: 0, estimatedUsdPartial: false,
            inputTokens: total, outputTokens: 0, runsMeasured: 4, runsTotal: 8,
            runsUnmeasured: 4, runsZero: 0, totalTokens: total, estimatedUsd: nil
        )
    }

    private func summary(_ rows: [ExecutionCostRow]) -> TokenUsageFormatter.WorkItemCostSummary {
        TokenUsageFormatter.workItemCostSummary(TaskCostReport(
            workItemId: "item", shortId: nil, byExecution: rows, generatedAtEpochS: 0,
            name: "Item", overall: measurement(100), pricingGaps: [], revisionsIncluded: 0
        ), estimateUsd: false)
    }

    func testLargestFiveExecutionsAndOverflowKeepOverallCoverage() {
        let rows = (1...8).map { index in
            ExecutionCostRow(
                executionId: "execution-\(index)", kind: "implementation", models: [],
                status: "completed", measurement: measurement(Int64(index))
            )
        }
        let result = summary(rows)
        XCTAssertEqual(result.executions.map(\.id), [8, 7, 6, 5, 4].map { "execution-\($0)" })
        XCTAssertEqual(result.remainingExecutions, 3)
        XCTAssertEqual(result.compactRuns, "4/8 runs measured")
        XCTAssertEqual(result.total.display, "100 floor")
        XCTAssertEqual(result.runsDetail, "4 with no recorded tokens (unknown, not zero)")
        XCTAssertFalse(result.notes.isEmpty)
    }

    func testEmptyAndShortListsHaveNoOverflowAndTiesAreStable() {
        XCTAssertTrue(summary([]).executions.isEmpty)
        XCTAssertEqual(summary([]).remainingExecutions, 0)
        let rows = ["b", "a"].map {
            ExecutionCostRow(
                executionId: $0, kind: "review", models: [], status: "completed", measurement: measurement(1)
            )
        }
        XCTAssertEqual(summary(rows).executions.map(\.id), ["a", "b"])
        XCTAssertEqual(summary(rows).remainingExecutions, 0)
    }
}
