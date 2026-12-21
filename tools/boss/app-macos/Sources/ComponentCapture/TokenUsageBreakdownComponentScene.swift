import SwiftUI

/// The real Token Usage window on its Breakdown tab, backed by a fixture
/// report and a disconnected model.
@MainActor
enum TokenUsageBreakdownComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 620)

    static let scene = ComponentCaptureScene(
        name: "token-usage-breakdown",
        summary: "Token Usage window: Breakdown tab and its coverage footer",
        defaultSize: defaultSize,
        states: ["populated", "empty", "older-engine", "error"],
        makeView: { context in
            let state = context.state ?? "populated"
            let model = ComponentCaptureContext.makeDisconnectedModel()
            // The window builds its table when a report arrives, not on appear.
            DispatchQueue.main.async {
                model.tokenUsage.report = report(state: state)
                if state == "error" {
                    model.tokenUsage.error = "The engine did not answer in time."
                }
            }
            return AnyView(
                TokenUsageWindow(chatModel: model)
                    .environmentObject(model)
                    .frame(width: context.size.width, height: context.size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )

    private static func measurement(
        runs: UInt32, unmeasured: UInt32 = 0, creditBilled: UInt32 = 0, usd: Double?
    ) -> CostMeasurement {
        let measured = runs - unmeasured - creditBilled
        return CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: nil,
            cacheCreationTokens: nil, cacheReadTokens: measured > 0 ? Int64(measured) * 4_000_000 : nil,
            estimatedUsdPartial: false,
            inputTokens: measured > 0 ? Int64(measured) * 200_000 : nil,
            outputTokens: measured > 0 ? Int64(measured) * 30_000 : nil,
            runsMeasured: measured, runsTotal: runs, runsUnmeasured: unmeasured, runsZero: 0,
            totalTokens: Int64(measured) * 4_230_000, estimatedUsd: usd,
            runsExcludedCreditBilled: creditBilled
        )
    }

    private static func group(_ driver: String, _ measurement: CostMeasurement) -> UsageGroup {
        UsageGroup(
            key: [UsageGroupKey(dimension: .driver, value: driver, label: driver)],
            measurement: measurement, subgroups: [], tasks: [], taskless: []
        )
    }

    private static func driver(
        _ name: String, priced: UInt32 = 0, unpriced: [UnpricedCauseCount] = [], unmeasured: UInt32 = 0,
        creditBilled: UInt32 = 0, neverLaunched: UInt32 = 0, cacheWrites: UInt32 = 0
    ) -> DriverUsageCoverage {
        let unpricedRuns = unpriced.reduce(0) { $0 + $1.runs }
        let measured = priced + unpricedRuns
        let full = { (name: String) in
            TokenClassCoverage(class: name, measured: measured, notProvided: 0, missing: unmeasured)
        }
        return DriverUsageCoverage(
            driver: name, runsTotal: measured + unmeasured + creditBilled + neverLaunched,
            runsMeasured: measured, runsPriced: priced, runsUnpriced: unpricedRuns,
            runsCreditBilled: creditBilled, runsUnmeasured: unmeasured, runsNeverLaunched: neverLaunched,
            classes: creditBilled > 0 ? [] : [
                full("input"), full("output"),
                TokenClassCoverage(
                    class: "cache_creation", measured: cacheWrites,
                    notProvided: name == "claude" ? 0 : measured + unmeasured - cacheWrites,
                    missing: name == "claude" ? measured + unmeasured - cacheWrites : 0
                ),
                full("cache_read"),
            ],
            unpricedCauses: unpriced
        )
    }

    private static let driverCoverage = [
        driver("agy", priced: 306, unmeasured: 4),
        driver("claude", priced: 602, unpriced: [
            UnpricedCauseCount(cause: "model_mixed", runs: 4),
            UnpricedCauseCount(cause: "unknown_model", runs: 2),
        ], unmeasured: 5, neverLaunched: 7, cacheWrites: 608),
        driver("codex", priced: 474, unmeasured: 4, neverLaunched: 2, cacheWrites: 200),
        driver("grok", priced: 132, unmeasured: 15, neverLaunched: 3),
        driver("kiro", creditBilled: 42),
    ]

    private static func report(state: String) -> TokenUsageRowsReport {
        let empty = state == "empty"
        let now: Int64 = 1_797_033_600
        let groups = empty ? [] : [
            group("agy", measurement(runs: 310, unmeasured: 4, usd: 512.40)),
            group("claude", measurement(runs: 620, unmeasured: 12, usd: 2_140.75)),
            group("codex", measurement(runs: 480, unmeasured: 6, usd: 890.10)),
            group("grok", measurement(runs: 150, unmeasured: 18, usd: 96.30)),
            group("kiro", measurement(runs: 42, creditBilled: 42, usd: nil)),
        ]
        return TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: empty ? 0 : 900, runsPartial: empty ? 0 : 620, runsTotal: empty ? 0 : 1_602,
                runsUnmeasured: empty ? 0 : 40, runsZero: 0, byCaveat: [], notes: [],
                runsPriceable: nil, runsExcludedCreditBilled: empty ? 0 : 42,
                byDriver: empty || state == "older-engine" ? [] : driverCoverage
            ),
            generatedAtEpochS: now,
            overall: empty ? .empty : measurement(runs: 1_602, unmeasured: 40, creditBilled: 42, usd: 3_639.55),
            runCap: 5_000, sinceEpochS: now - 7 * 86_400, spansCaptureBoundary: false, truncated: false,
            untilEpochS: now, dimensionValues: [], groupBy: [.driver], groups: groups,
            pricingGaps: [], taskless: [], tasks: []
        )
    }
}
