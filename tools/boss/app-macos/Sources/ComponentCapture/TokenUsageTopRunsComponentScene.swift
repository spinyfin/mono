import SwiftUI

/// The Token Usage window's Top runs tab over a fixture reply, demonstrating
/// both the per-model unpriced notice (current engine) and the legacy
/// names-only fallback note (older engine without `driver_coverage`).
@MainActor
enum TokenUsageTopRunsComponentScene {
    static let defaultSize = CGSize(width: 1180, height: 620)

    static let scene = ComponentCaptureScene(
        name: "token-usage-top-runs",
        summary: "Token Usage window, Top runs tab",
        defaultSize: defaultSize,
        states: ["unpriced", "legacy-fallback", "priced"],
        makeView: { context in
            let state = context.state ?? "unpriced"
            let report = fixtureReport(state: state)
            return AnyView(
                TokenUsageTopRunsView(
                    report: report,
                    loading: false,
                    estimateUsd: true,
                    connected: true,
                    roots: [],
                    spansCaptureBoundary: false
                )
                .frame(width: context.size.width, height: context.size.height)
                .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )

    private static func fixtureReport(state: String) -> TopCostReport {
        let now: Int64 = 1_797_033_600
        let rows = [
            CostTopRow(
                executionId: "exec_1",
                runId: "run_1",
                workItemId: "task_1",
                shortId: 1204,
                cacheCreationTokens: 120_000,
                cacheReadTokens: 2_800_000,
                inputTokens: 450_000,
                kind: "chore_implementation",
                name: "Retry artifact upload on dropped connection",
                outputTokens: 85_000,
                status: "completed",
                totalTokens: 3_455_000,
                driver: "claude",
                estimatedUsd: 11.40,
                model: "claude-sonnet-4-6",
                startedAtEpochS: now - 3_600
            ),
            CostTopRow(
                executionId: "exec_2",
                runId: "run_2",
                workItemId: "task_2",
                shortId: 1187,
                cacheCreationTokens: 90_000,
                cacheReadTokens: 1_950_000,
                inputTokens: 310_000,
                kind: "revision_implementation",
                name: "Cache dependency graph between builds",
                outputTokens: 64_000,
                status: "completed",
                totalTokens: 2_414_000,
                driver: "claude",
                estimatedUsd: nil,
                model: "claude-opus-5-7",
                startedAtEpochS: now - 7_200
            ),
            CostTopRow(
                executionId: "exec_3",
                runId: "run_3",
                workItemId: "task_3",
                shortId: 1221,
                cacheCreationTokens: 0,
                cacheReadTokens: 1_100_000,
                inputTokens: 240_000,
                kind: "pr_review",
                name: "Keep sidebar width across launches",
                outputTokens: 42_000,
                status: "completed",
                totalTokens: 1_382_000,
                driver: "codex",
                estimatedUsd: nil,
                model: "gpt-6-codex-mini",
                startedAtEpochS: now - 10_800
            ),
        ]
        let hasGaps = state != "priced"
        let hasCoverage = state == "unpriced"
        return TopCostReport(
            rows: rows,
            excludedUnmeasuredCount: 0,
            unmeasuredCoordinator: [],
            excludedUnmeasuredByKind: [],
            generatedAtEpochS: now,
            limit: 100,
            pricingGaps: hasGaps ? TokenUsageUnpricedFixtures.pricingGaps : [],
            driverCoverage: hasCoverage ? TokenUsageUnpricedFixtures.driverCoverage() : [],
            sinceEpochS: now - 7 * 86_400,
            truncated: false,
            untilEpochS: now
        )
    }
}
