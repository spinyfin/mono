import SwiftUI

/// The Token Usage window's Over time tab over a fixture series reply, with
/// USD estimate enabled so the unpriced-model notice beside the Estimated USD
/// card can be checked headlessly in light and dark mode.
@MainActor
enum TokenUsageOverTimeComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 1140)

    static let scene = ComponentCaptureScene(
        name: "token-usage-over-time",
        summary: "Token Usage window, Over time tab",
        defaultSize: defaultSize,
        states: ["populated", "unpriced", "harness", "vendor", "amazon"],
        makeView: { context in
            let unpriced = context.state == "unpriced"
            var report = fixtureReport(unpriced: unpriced)
            if let state = context.state, ["harness", "vendor", "amazon"].contains(state) {
                let values = state == "harness" ? ["agy", "opencode"] : (state == "amazon" ? ["amazon", "amazon"] : ["anthropic", "mixed"])
                report.groupBy = state == "harness" ? .harness : .modelVendor
                report.groups = Array(Set(values)).sorted()
                report.buckets = report.buckets.map { bucket in
                    var bucket = bucket
                    bucket.cells = (state == "amazon" ? Array(bucket.cells.prefix(1)) : bucket.cells).enumerated().map { index, cell in
                        var cell = cell
                        cell.group = values[index]
                        return cell
                    }
                    return bucket
                }
            }
            return AnyView(
                TokenUsageOverTimeView(
                    report: report,
                    loading: false,
                    estimateUsd: true,
                    connected: true,
                    requestedGroupBy: report.groupBy,
                    initial: TokenUsageOverTimeInitial(tokensByClass: false)
                )
                .frame(width: context.size.width, height: context.size.height)
                .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )

    private static func fixtureReport(unpriced: Bool) -> TokenUsageSeriesReport {
        let day: Int64 = 86_400
        let start: Int64 = 1_796_428_800
        func cell(group: String, tokens: Int64, usd: Double, partial: Bool) -> UsageCell {
            UsageCell(
                distinctPrs: 2,
                executionsCompleted: 3,
                group: group,
                measurement: CostMeasurement(
                    usageUnavailable: [],
                    tokensPartial: false,
                    agentActiveMs: 3_600_000,
                    cacheCreationTokens: 100_000,
                    cacheReadTokens: 200_000,
                    estimatedUsdPartial: partial,
                    inputTokens: 400_000,
                    outputTokens: 300_000,
                    runsMeasured: 4,
                    runsTotal: 4,
                    runsUnmeasured: 0,
                    runsZero: 0,
                    totalTokens: tokens,
                    estimatedUsd: usd
                ),
                ratios: UsageRatios(
                    tokensPerActiveHour: Double(tokens),
                    tokensPerRun: Double(tokens) / 4,
                    usdPerRun: usd / 4
                ),
                tasksCompleted: 2,
                tasksCompletedCost: .empty,
                shareOfBucketTotalTokens: group == "claude" ? 0.6 : 0.4
            )
        }
        let buckets = (0..<5).map { offset in
            let ts = start + Int64(offset) * day
            let scale = Double(offset + 1)
            return UsageBucket(
                startEpochS: ts,
                cells: [
                    cell(group: "claude", tokens: Int64(1_200_000 * scale), usd: 4.5 * scale, partial: unpriced),
                    cell(group: "codex", tokens: Int64(800_000 * scale), usd: 2.1 * scale, partial: unpriced),
                ]
            )
        }
        return TokenUsageSeriesReport(
            bucketSecs: day,
            bucketWidth: .day,
            captureStartEpochS: start - 30 * day,
            coverage: UsageSeriesCoverage(
                byCaveat: [],
                notes: [],
                runsExcludedFromActiveHour: 0,
                dataFromEpochS: start,
                dimensionFromEpochS: start,
                byDriver: unpriced ? TokenUsageUnpricedFixtures.driverCoverage() : []
            ),
            generatedAtEpochS: start + 5 * day,
            sinceEpochS: start,
            spansCaptureBoundary: false,
            untilEpochS: start + 5 * day,
            buckets: buckets,
            groups: ["claude", "codex"],
            pricingGaps: unpriced ? TokenUsageUnpricedFixtures.pricingGaps : [],
            groupBy: .driver,
            groupLabels: ["claude": "Claude", "codex": "Codex"]
        )
    }
}
