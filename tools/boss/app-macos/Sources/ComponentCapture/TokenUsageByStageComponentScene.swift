import SwiftUI

/// Shared unpriced-model driver coverage fixture used by the By stage, Waste,
/// Over time and Top runs component-capture scenes so every tab demonstrates
/// the same realistic `TokenUsageUnpricedNotice` layout.
enum TokenUsageUnpricedFixtures {
    static let pricingGaps = ["claude-opus-5-7", "<mixed>", "claude-haiku-5-9", "gpt-6-codex-mini"]

    static func driverCoverage() -> [DriverUsageCoverage] {
        var claude = DriverUsageCoverage(
            driver: "claude",
            runsTotal: 620,
            runsMeasured: 608,
            runsPriced: 152,
            runsUnpriced: 456,
            runsCreditBilled: 0,
            runsUnmeasured: 12,
            runsNeverLaunched: 0,
            classes: [],
            unpricedCauses: [
                UnpricedCauseCount(cause: "unknown_model", runs: 450),
                UnpricedCauseCount(cause: "model_mixed", runs: 6),
            ]
        )
        claude.unpricedModels = [
            UnpricedModelUsage(cause: "unknown_model", model: "claude-opus-5-7", runs: 40, tokens: 92_000_000, tokenShare: 0.0358),
            UnpricedModelUsage(cause: "model_mixed", model: "<mixed>", runs: 6, tokens: 21_000_000, tokenShare: 0.0082),
            UnpricedModelUsage(cause: "unknown_model", model: "claude-haiku-5-9", runs: 410, tokens: 1_900_000, tokenShare: 0.0007),
        ]

        var codex = DriverUsageCoverage(
            driver: "codex",
            runsTotal: 480,
            runsMeasured: 474,
            runsPriced: 444,
            runsUnpriced: 30,
            runsCreditBilled: 0,
            runsUnmeasured: 6,
            runsNeverLaunched: 0,
            classes: [],
            unpricedCauses: [UnpricedCauseCount(cause: "unknown_model", runs: 30)]
        )
        codex.unpricedModels = [
            UnpricedModelUsage(cause: "unknown_model", model: "gpt-6-codex-mini", runs: 30, tokens: 14_000_000, tokenShare: 0.0070),
        ]

        return [claude, codex]
    }

    static func apply(to report: TokenUsageStageBreakdownReport) -> TokenUsageStageBreakdownReport {
        var copy = report
        let unpricedTokens: Int64 = 128_900_000
        copy.overall.estimatedUsdPartial = true
        copy.overall.unpricedTokens = unpricedTokens
        copy.pricingGaps = pricingGaps
        copy.coverage.byDriver = driverCoverage()
        return copy
    }
}

/// The Token Usage window on its By stage tab, with fixture data and USD
/// estimate enabled so the unpriced-model notice and minimum markers can be
/// checked headlessly.
@MainActor
enum TokenUsageByStageComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 860)

    static let scene = ComponentCaptureScene(
        name: "token-usage-by-stage",
        summary: "Token Usage window, By stage tab",
        defaultSize: defaultSize,
        states: ["populated", "unpriced", "empty"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let state = context.state ?? "populated"
            let captureScene: TokenUsageCaptureScene = state == "empty" ? .byStageEmpty : .byStagePartial
            BossDefaults.store.set(true, forKey: TokenUsageEstimatePreference.key)
            var report = TokenUsageByStageFixtures.report(state == "empty" ? .empty : .partial)
            if state == "unpriced" {
                report = TokenUsageUnpricedFixtures.apply(to: report)
            }
            model.tokenUsageStageBreakdown.report = report
            model.tokenUsageStageBreakdown.receivedAt = Date()
            return AnyView(
                TokenUsageWindow(chatModel: model, captureScene: captureScene)
                    .frame(width: context.size.width, height: context.size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )
}
