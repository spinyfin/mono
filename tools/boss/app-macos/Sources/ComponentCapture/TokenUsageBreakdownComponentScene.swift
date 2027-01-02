import SwiftUI

/// The real Token Usage window on its Breakdown tab, backed by a fixture
/// report and a disconnected model, with the USD estimate switched on.
@MainActor
enum TokenUsageBreakdownComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 620)

    static let scene = ComponentCaptureScene(
        name: "token-usage-breakdown",
        summary: "Token Usage window: Breakdown tab and its coverage footer",
        defaultSize: defaultSize,
        states: [
            "populated", "several-unpriced", "one-unpriced", "all-unpriced", "all-priced",
            "empty", "older-engine", "error",
            "harness", "vendor", "vendor-single", "vendor-mixed",
        ],
        makeView: { context in
            let state = context.state ?? "populated"
            let model = ComponentCaptureContext.makeDisconnectedModel()
            BossDefaults.store.set(true, forKey: TokenUsageEstimatePreference.key)
            // The window builds its table when a report arrives, not on appear.
            DispatchQueue.main.async {
                model.tokenUsage.report = report(state: state)
                if state == "error" {
                    model.tokenUsage.error = "The engine did not answer in time."
                }
            }
            return AnyView(
                TokenUsageWindow(chatModel: model, captureGroupBy: state == "harness" ? .harness : (state.hasPrefix("vendor") ? .modelVendor : nil))
                    .environmentObject(model)
                    .frame(width: context.size.width, height: context.size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )

    /// Usage of one model that the fixture reports without a list price.
    private struct Unpriced {
        var cause = "unknown_model"
        var model: String?
        var runs: UInt32
        var tokens: Int64
    }

    private struct DriverFixture {
        var name: String
        var runs: UInt32
        var unmeasured: UInt32 = 0
        var creditBilled: UInt32 = 0
        var usd: Double?
        var unpriced: [Unpriced] = []

        var measured: UInt32 { runs - unmeasured - creditBilled }
        var totalTokens: Int64 { Int64(measured) * 4_230_000 }
    }

    private static func fixtures(state: String) -> [DriverFixture] {
        var claude = DriverFixture(name: "claude", runs: 620, unmeasured: 12, usd: 2_140.75)
        var codex = DriverFixture(name: "codex", runs: 480, unmeasured: 6, usd: 890.10)
        var grok = DriverFixture(name: "grok", runs: 150, unmeasured: 18, usd: 96.30)
        switch state {
        case "all-priced":
            break
        case "one-unpriced":
            claude.unpriced = [Unpriced(model: "claude-opus-5-7", runs: 40, tokens: 92_000_000)]
        case "all-unpriced":
            grok.usd = nil
            grok.unpriced = [Unpriced(model: "grok-code-9", runs: grok.measured, tokens: grok.totalTokens)]
        default:
            claude.unpriced = [
                Unpriced(model: "claude-opus-5-7", runs: 40, tokens: 92_000_000),
                Unpriced(cause: "model_mixed", model: "<mixed>", runs: 6, tokens: 21_000_000),
                Unpriced(model: "claude-haiku-5-9", runs: 410, tokens: 1_900_000),
            ]
            codex.unpriced = [Unpriced(model: "gpt-6-codex-mini", runs: 30, tokens: 14_000_000)]
        }
        return [
            DriverFixture(name: "agy", runs: 310, unmeasured: 4, usd: 512.40),
            claude, codex, grok,
            DriverFixture(name: "kiro", runs: 42, creditBilled: 42),
        ]
    }

    private static func causes(_ unpriced: [Unpriced]) -> [UnpricedCauseCount] {
        Dictionary(grouping: unpriced, by: \.cause)
            .map { UnpricedCauseCount(cause: $0.key, runs: $0.value.reduce(0) { $0 + $1.runs }) }
            .sorted { ($1.runs, $0.cause) < ($0.runs, $1.cause) }
    }

    private static func measurement(_ drivers: [DriverFixture]) -> CostMeasurement {
        let sum = { (value: (DriverFixture) -> UInt32) in drivers.reduce(0) { $0 + value($1) } }
        let measured = sum(\.measured)
        let unpriced = drivers.flatMap(\.unpriced)
        let priced = drivers.compactMap(\.usd)
        var result = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: nil,
            cacheCreationTokens: nil, cacheReadTokens: measured > 0 ? Int64(measured) * 4_000_000 : nil,
            estimatedUsdPartial: !unpriced.isEmpty,
            inputTokens: measured > 0 ? Int64(measured) * 200_000 : nil,
            outputTokens: measured > 0 ? Int64(measured) * 30_000 : nil,
            runsMeasured: measured, runsTotal: sum(\.runs), runsUnmeasured: sum(\.unmeasured), runsZero: 0,
            totalTokens: Int64(measured) * 4_230_000,
            estimatedUsd: priced.isEmpty ? nil : priced.reduce(0, +),
            runsExcludedCreditBilled: sum(\.creditBilled),
            // The engine names only billing exclusions on a measurement;
            // missing prices are listed per driver.
            unpricedCauses: sum(\.creditBilled) > 0
                ? [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: sum(\.creditBilled))]
                : []
        )
        result.unpricedTokens = unpriced.reduce(0) { $0 + $1.tokens }
        return result
    }

    private static func group(_ fixture: DriverFixture) -> UsageGroup {
        UsageGroup(
            key: [UsageGroupKey(dimension: .driver, value: fixture.name, label: fixture.name)],
            measurement: measurement([fixture]), subgroups: [], tasks: [], taskless: []
        )
    }

    private static func coverage(_ fixture: DriverFixture) -> DriverUsageCoverage {
        let name = fixture.name
        let unpricedRuns = fixture.unpriced.reduce(0) { $0 + $1.runs }
        let measured = fixture.measured
        let unmeasured = fixture.unmeasured
        let cacheWrites: UInt32 = name == "claude" ? measured : (name == "codex" ? 200 : 0)
        let full = { (name: String) in
            TokenClassCoverage(class: name, measured: measured, notProvided: 0, missing: unmeasured)
        }
        var result = DriverUsageCoverage(
            driver: name, runsTotal: fixture.runs,
            runsMeasured: measured, runsPriced: measured - unpricedRuns, runsUnpriced: unpricedRuns,
            runsCreditBilled: fixture.creditBilled, runsUnmeasured: unmeasured, runsNeverLaunched: 0,
            classes: fixture.creditBilled > 0 ? [] : [
                full("input"), full("output"),
                TokenClassCoverage(
                    class: "cache_creation", measured: cacheWrites,
                    notProvided: name == "claude" ? 0 : measured + unmeasured - cacheWrites,
                    missing: name == "claude" ? measured + unmeasured - cacheWrites : 0
                ),
                full("cache_read"),
            ],
            unpricedCauses: causes(fixture.unpriced)
        )
        result.unpricedModels = fixture.unpriced
            .sorted { $0.tokens > $1.tokens }
            .map {
                UnpricedModelUsage(
                    cause: $0.cause, model: $0.model, runs: $0.runs, tokens: $0.tokens,
                    tokenShare: Double($0.tokens) / Double(fixture.totalTokens)
                )
            }
        return result
    }

    private static func report(state: String) -> TokenUsageRowsReport {
        let empty = state == "empty"
        let now: Int64 = 1_797_033_600
        let drivers = empty ? [] : fixtures(state: state)
        let dimension: UsageDimension = state == "harness" ? .harness : (state.hasPrefix("vendor") ? .modelVendor : .driver)
        let values = state == "harness" ? ["agy", "claude", "codex"] : (state == "vendor-mixed" ? ["mixed", "(none)", "other"] : ["google", "anthropic", "openai"])
        let selectedDrivers = state == "vendor-single" ? Array(drivers.prefix(1)) : (dimension == .driver ? drivers : Array(drivers.prefix(values.count)))
        let overall = empty ? CostMeasurement.empty : measurement(selectedDrivers)
        let groups = selectedDrivers.enumerated().map { index, fixture in
            var result = group(fixture)
            if dimension != .driver {
                result.key = [UsageGroupKey(dimension: dimension, value: values[index], label: values[index])]
            }
            return result
        }
        return TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: empty ? 0 : 900, runsPartial: empty ? 0 : 620, runsTotal: overall.runsTotal,
                runsUnmeasured: overall.runsUnmeasured, runsZero: 0, byCaveat: [], notes: [],
                runsPriceable: nil, runsExcludedCreditBilled: overall.runsExcludedCreditBilled,
                byDriver: state == "older-engine" ? [] : selectedDrivers.map(coverage)
            ),
            generatedAtEpochS: now,
            overall: overall,
            runCap: 5_000, sinceEpochS: now - 7 * 86_400, spansCaptureBoundary: false, truncated: false,
            untilEpochS: now, dimensionValues: dimension == .driver ? [] : [UsageDimensionValues(dimension: dimension, values: groups.map { UsageDimensionValue(value: $0.key[0].value, label: $0.key[0].label, runs: $0.measurement.runsTotal) })], groupBy: [dimension], groups: groups,
            pricingGaps: [], taskless: [], tasks: []
        )
    }
}
