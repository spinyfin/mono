import SwiftUI

/// Renders all seven Token Usage surfaces that display Kiro's credit-derived
/// dollar figures and updated explanatory wording.
@MainActor
enum TokenUsageKiroDerivedComponentScene {
    static let defaultSize = CGSize(width: 1280, height: 760)

    static let scene = ComponentCaptureScene(
        name: "token-usage-kiro-derived",
        summary: "Token Usage surfaces with derived Kiro credit-to-dollar figures",
        defaultSize: defaultSize,
        states: [
            "breakdown",
            "measurement-summary",
            "top-runs",
            "work-item-cost",
            "over-time",
            "over-time-per-run",
            "by-stage",
            "by-stage-kiro-only",
            "waste",
        ],
        makeView: { context in
            let state = context.state ?? "breakdown"
            return AnyView(view(state: state, size: context.size))
        }
    )

    private static let derivedFour = CreditUsdDerivation(
        unit: "kiro_credit",
        credits: 4,
        usdPerCredit: 0.04,
        usd: 0.16
    )

    private static let derivedTwelve = CreditUsdDerivation(
        unit: "kiro_credit",
        credits: 12,
        usdPerCredit: 0.04,
        usd: 0.48
    )

    private static let derivedTwentyFive = CreditUsdDerivation(
        unit: "kiro_credit",
        credits: 25,
        usdPerCredit: 0.04,
        usd: 1.0
    )

    private static func view(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        BossDefaults.store.set(true, forKey: TokenUsageEstimatePreference.key)
        BossDefaults.store.set(true, forKey: WorkItemCostDetailsPreference.key)

        switch state {
        case "measurement-summary":
            let node = breakdownKiroGroupNode()
            return AnyView(
                TokenUsageInspector(node: node, spansCaptureBoundary: false, onReveal: {})
                    .frame(width: size.width, height: size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )

        case "top-runs":
            return AnyView(
                TokenUsageTopRunsView(
                    report: topRunsReport(),
                    loading: false,
                    estimateUsd: true,
                    connected: true,
                    roots: [],
                    spansCaptureBoundary: false
                )
                .frame(width: size.width, height: size.height)
                .background(Color(nsColor: .windowBackgroundColor))
            )

        case "work-item-cost":
            let report = workItemCostReport()
            model.workItemCosts[report.workItemId] = WorkItemCostSessionState(report: report)
            return AnyView(
                WorkItemCostSection(model: model, workItemId: report.workItemId)
                    .padding(20)
                    .frame(width: size.width, height: size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )

        case "over-time":
            return AnyView(
                TokenUsageOverTimeView(
                    report: seriesReport(),
                    loading: false,
                    estimateUsd: true,
                    connected: true,
                    requestedGroupBy: .driver,
                    initial: TokenUsageOverTimeInitial(
                        usdNormalizer: .perCompletedExecution,
                        tokensByClass: false,
                        hover: TokenUsageHover(bucketIndex: 2, card: .usd)
                    )
                )
                .frame(width: size.width, height: size.height)
                .background(Color(nsColor: .windowBackgroundColor))
            )

        case "over-time-per-run":
            return AnyView(
                TokenUsageOverTimeView(
                    report: mixedPerRunSeriesReport(),
                    loading: false,
                    estimateUsd: true,
                    connected: true,
                    requestedGroupBy: nil,
                    initial: TokenUsageOverTimeInitial(
                        usdNormalizer: .perRun,
                        tokensByClass: false,
                        hover: TokenUsageHover(bucketIndex: 2, card: .usd)
                    )
                )
                .frame(width: size.width, height: size.height)
                .background(Color(nsColor: .windowBackgroundColor))
            )

        case "by-stage":
            model.tokenUsageStageBreakdown.report = stageReport()
            model.tokenUsageStageBreakdown.receivedAt = Date()
            return AnyView(
                TokenUsageWindow(chatModel: model, captureScene: .byStageDrivers)
                    .frame(width: size.width, height: size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )

        case "by-stage-kiro-only":
            return AnyView(
                TokenUsageByStageView(
                    report: kiroOnlyStageReport(),
                    loading: false,
                    estimateUsd: true,
                    connected: true
                )
                .frame(width: size.width, height: size.height)
                .background(Color(nsColor: .windowBackgroundColor))
            )

        case "waste":
            model.tokenUsageStageBreakdown.report = wasteReport()
            model.tokenUsageStageBreakdown.receivedAt = Date()
            return AnyView(
                TokenUsageWindow(chatModel: model, captureScene: .waste)
                    .frame(width: size.width, height: size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )

        default:
            DispatchQueue.main.async {
                model.tokenUsage.report = breakdownReport()
            }
            return AnyView(
                TokenUsageWindow(chatModel: model)
                    .environmentObject(model)
                    .frame(width: size.width, height: size.height)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    }

    // MARK: - Fixtures

    private static func kiroOnlyMeasurement(
        runs: UInt32 = 1,
        derived: CreditUsdDerivation = derivedFour,
        partial: Bool = false
    ) -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: nil,
            cacheCreationTokens: nil,
            cacheReadTokens: nil,
            estimatedUsdPartial: partial,
            inputTokens: nil,
            outputTokens: nil,
            runsMeasured: 0,
            runsTotal: runs,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: 0,
            estimatedUsd: derived.usd,
            runsExcludedCreditBilled: runs,
            providerCredits: [
                ProviderCreditTotals(
                    unit: "kiro_credit",
                    runsWithCredits: runs,
                    main: derived.credits,
                    runsWithMain: runs
                ),
            ],
            creditDerivedUsd: [derived]
        )
    }

    private static func breakdownReport() -> TokenUsageRowsReport {
        let now: Int64 = 1_797_033_600
        let claude = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 3_600_000,
            cacheCreationTokens: 120_000, cacheReadTokens: 2_800_000,
            estimatedUsdPartial: false, inputTokens: 450_000, outputTokens: 85_000,
            runsMeasured: 4, runsTotal: 4, runsUnmeasured: 0, runsZero: 0,
            totalTokens: 3_455_000, estimatedUsd: 11.40
        )
        let kiro = kiroOnlyMeasurement(runs: 2, derived: derivedFour, partial: true)
        let overall = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 3_600_000,
            cacheCreationTokens: 120_000, cacheReadTokens: 2_800_000,
            estimatedUsdPartial: true, inputTokens: 450_000, outputTokens: 85_000,
            runsMeasured: 4, runsTotal: 6, runsUnmeasured: 0, runsZero: 0,
            totalTokens: 3_455_000, estimatedUsd: 11.56,
            runsExcludedCreditBilled: 2,
            providerCredits: kiro.providerCredits,
            creditDerivedUsd: [derivedFour]
        )
        return TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: 4, runsPartial: 0, runsTotal: 6,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [],
                runsPriceable: 4, runsExcludedCreditBilled: 2
            ),
            generatedAtEpochS: now,
            overall: overall,
            runCap: 5_000,
            sinceEpochS: now - 7 * 86_400,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: now,
            dimensionValues: [],
            groupBy: [.driver],
            groups: [
                UsageGroup(
                    key: [UsageGroupKey(dimension: .driver, value: "claude", label: "Claude")],
                    measurement: claude, subgroups: [], tasks: [], taskless: []
                ),
                UsageGroup(
                    key: [UsageGroupKey(dimension: .driver, value: "kiro", label: "Kiro")],
                    measurement: kiro, subgroups: [], tasks: [], taskless: []
                ),
            ],
            pricingGaps: [],
            taskless: [],
            tasks: []
        )
    }

    private static func breakdownKiroGroupNode() -> TokenUsageTableNode {
        let measurement = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 3_600_000,
            cacheCreationTokens: 120_000, cacheReadTokens: 2_800_000,
            estimatedUsdPartial: true, inputTokens: 450_000, outputTokens: 85_000,
            runsMeasured: 4, runsTotal: 6, runsUnmeasured: 0, runsZero: 0,
            totalTokens: 3_455_000, estimatedUsd: 11.56,
            runsExcludedCreditBilled: 2,
            providerCredits: [
                ProviderCreditTotals(
                    unit: "kiro_credit",
                    runsWithCredits: 2,
                    main: 4.0,
                    runsWithMain: 2
                ),
            ],
            creditDerivedUsd: [derivedFour]
        )
        let report = TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: 4, runsPartial: 0, runsTotal: 6,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [],
                runsPriceable: 4, runsExcludedCreditBilled: 2
            ),
            generatedAtEpochS: 1_797_033_600,
            overall: measurement,
            runCap: 5_000,
            sinceEpochS: 1_796_428_800,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 1_797_033_600,
            dimensionValues: [],
            groupBy: [.driver],
            groups: [
                UsageGroup(
                    key: [UsageGroupKey(dimension: .driver, value: "kiro", label: "Kiro (mixed window)")],
                    measurement: measurement, subgroups: [], tasks: [], taskless: []
                ),
            ],
            pricingGaps: [],
            taskless: [],
            tasks: []
        )
        return TokenUsageTree.build(report)[0]
    }

    private static func topRunsReport() -> TopCostReport {
        let now: Int64 = 1_797_033_600
        return TopCostReport(
            rows: [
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
            ],
            excludedUnmeasuredCount: 0,
            unmeasuredCoordinator: [],
            excludedUnmeasuredByKind: [],
            generatedAtEpochS: now,
            limit: 100,
            pricingGaps: [],
            sinceEpochS: now - 7 * 86_400,
            truncated: false,
            untilEpochS: now,
            excludedCreditBilledCount: 2,
            creditRows: [
                CostCreditTopRow(
                    executionId: "exec_k1",
                    runId: "run_k1",
                    workItemId: "task_k1",
                    shortId: 1301,
                    kind: "chore_implementation",
                    name: "Label derived Kiro dollars in Usage window",
                    status: "completed",
                    driver: "kiro",
                    model: "claude-sonnet-5-5",
                    startedAtEpochS: now - 1_800,
                    providerCredits: RunProviderCredits(
                        unit: "kiro_credit", main: 4.0, auxiliary: 0.25, basis: "session_cumulative"
                    ),
                    creditDerivedUsd: derivedFour
                ),
                CostCreditTopRow(
                    executionId: "exec_k2",
                    runId: "run_k2",
                    workItemId: "task_k2",
                    shortId: 1302,
                    kind: "pr_review",
                    name: "Unrecorded Kiro credit run",
                    status: "completed",
                    driver: "kiro",
                    model: "claude-sonnet-5-5",
                    startedAtEpochS: now - 2_400,
                    providerCredits: nil,
                    unpriceableCause: "credit_billed_unpriced"
                ),
            ],
            creditRowsTruncated: false,
            creditTotals: [
                ProviderCreditTotals(
                    unit: "kiro_credit",
                    runsWithCredits: 1,
                    main: 4.0,
                    runsWithMain: 1,
                    auxiliary: 0.25,
                    runsWithAuxiliary: 1
                ),
            ]
        )
    }

    private static func workItemCostReport() -> TaskCostReport {
        let kiro = kiroOnlyMeasurement(runs: 1, derived: derivedFour)
        let claude = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 120_000,
            cacheCreationTokens: 40_000, cacheReadTokens: 320_000,
            estimatedUsdPartial: false, inputTokens: 80_000, outputTokens: 20_000,
            runsMeasured: 1, runsTotal: 1, runsUnmeasured: 0, runsZero: 0,
            totalTokens: 460_000, estimatedUsd: 2.00
        )
        let overall = CostMeasurement(
            usageUnavailable: [], tokensPartial: false, agentActiveMs: 120_000,
            runsWithActiveTime: 1,
            cacheCreationTokens: 40_000, cacheReadTokens: 320_000,
            estimatedUsdPartial: false, inputTokens: 80_000, outputTokens: 20_000,
            runsMeasured: 1, runsTotal: 2, runsUnmeasured: 0, runsZero: 0,
            totalTokens: 460_000, estimatedUsd: 2.16,
            runsExcludedCreditBilled: 1,
            providerCredits: kiro.providerCredits,
            creditDerivedUsd: [derivedFour]
        )
        return TaskCostReport(
            workItemId: "task-kiro-derived",
            shortId: 1301,
            byExecution: [
                ExecutionCostRow(
                    executionId: "exec-claude", kind: "chore_implementation",
                    models: ["claude-sonnet-4-6"], status: "completed", measurement: claude
                ),
                ExecutionCostRow(
                    executionId: "exec-kiro", kind: "pr_review",
                    models: ["claude-sonnet-5-5"], status: "completed", measurement: kiro
                ),
            ],
            generatedAtEpochS: 1_797_033_600,
            name: "Mixed Claude and Kiro work item",
            overall: overall,
            pricingGaps: [],
            revisionsIncluded: 1,
            firstRunCreatedAtEpochS: 1_796_900_000,
            lastRunCreatedAtEpochS: 1_797_033_600
        )
    }

    private static func seriesReport() -> TokenUsageSeriesReport {
        let day: Int64 = 86_400
        let start: Int64 = 1_796_428_800
        let buckets = (0..<5).map { offset -> UsageBucket in
            let ts = start + Int64(offset) * day
            let scale = Double(offset + 1)
            let claudeUsd = 4.0 * scale
            let kiroCredits = 25.0 * scale
            let kiroUsd = kiroCredits * 0.04
            let kiroDerived = CreditUsdDerivation(
                unit: "kiro_credit", credits: kiroCredits, usdPerCredit: 0.04, usd: kiroUsd
            )
            let kiroCell = UsageCell(
                distinctPrs: 2,
                executionsCompleted: 2,
                group: "kiro",
                measurement: kiroOnlyMeasurement(runs: 4, derived: kiroDerived),
                ratios: UsageRatios(usdPerPr: kiroUsd / 2.0, usdPerCompletedExecution: kiroUsd / 2.0),
                tasksCompleted: 1,
                tasksCompletedCost: .empty,
                shareOfBucketTotalTokens: nil
            )
            let claudeCell = UsageCell(
                distinctPrs: 2,
                executionsCompleted: 2,
                group: "claude",
                measurement: CostMeasurement(
                    usageUnavailable: [], tokensPartial: false, agentActiveMs: 3_600_000,
                    cacheCreationTokens: 100_000, cacheReadTokens: 200_000,
                    estimatedUsdPartial: false, inputTokens: 400_000, outputTokens: 300_000,
                    runsMeasured: 4, runsTotal: 4, runsUnmeasured: 0, runsZero: 0,
                    totalTokens: Int64(1_000_000 * scale), estimatedUsd: claudeUsd
                ),
                ratios: UsageRatios(tokensPerRun: 250_000 * scale, usdPerRun: claudeUsd / 4.0, usdPerCompletedExecution: claudeUsd / 2.0, usdPerActiveHour: claudeUsd),
                tasksCompleted: 1,
                tasksCompletedCost: .empty,
                shareOfBucketTotalTokens: 1.0
            )
            return UsageBucket(startEpochS: ts, cells: [claudeCell, kiroCell])
        }
        return TokenUsageSeriesReport(
            bucketSecs: day,
            bucketWidth: .day,
            captureStartEpochS: start - 30 * day,
            coverage: UsageSeriesCoverage(
                byCaveat: [], notes: [], runsExcludedFromActiveHour: 0,
                dataFromEpochS: start, dimensionFromEpochS: start,
                runsExcludedCreditBilled: 20
            ),
            generatedAtEpochS: start + 5 * day,
            sinceEpochS: start,
            spansCaptureBoundary: false,
            untilEpochS: start + 5 * day,
            buckets: buckets,
            groups: ["claude", "kiro"],
            pricingGaps: [],
            groupBy: .driver,
            groupLabels: ["claude": "Claude", "kiro": "Kiro"]
        )
    }

    /// Mixed worker + Kiro cell with per-run and per-execution ratios so the
    /// Over-time Per run hover can recover the worker-run scale.
    private static func mixedPerRunSeriesReport() -> TokenUsageSeriesReport {
        let day: Int64 = 86_400
        let start: Int64 = 1_796_428_800
        let buckets = (0..<5).map { offset -> UsageBucket in
            let scale = Double(offset + 1)
            let derived = CreditUsdDerivation(
                unit: "kiro_credit",
                credits: 25 * scale,
                usdPerCredit: 0.04,
                usd: 1.0 * scale
            )
            let mixed = CostMeasurement(
                usageUnavailable: [],
                tokensPartial: false,
                agentActiveMs: 3_600_000,
                runsWithActiveTime: 1,
                cacheCreationTokens: 100_000,
                cacheReadTokens: 200_000,
                estimatedUsdPartial: false,
                inputTokens: 400_000,
                outputTokens: 300_000,
                runsMeasured: 2,
                runsTotal: 3,
                runsUnmeasured: 0,
                runsZero: 0,
                totalTokens: Int64(10_000 * scale),
                estimatedUsd: 10 * scale,
                runsExcludedCreditBilled: 1,
                creditDerivedUsd: [derived]
            )
            return UsageBucket(
                startEpochS: start + Int64(offset) * day,
                cells: [
                    UsageCell(
                        distinctPrs: 2,
                        executionsCompleted: 2,
                        group: "(all)",
                        measurement: mixed,
                        ratios: UsageRatios(
                            usdPerPr: 5 * scale,
                            usdPerRun: 5 * scale,
                            usdPerCompletedExecution: 2.5 * scale,
                            usdPerActiveHour: 4 * scale
                        ),
                        tasksCompleted: 1,
                        tasksCompletedCost: .empty,
                        shareOfBucketTotalTokens: 1.0
                    ),
                ]
            )
        }
        return TokenUsageSeriesReport(
            bucketSecs: day,
            bucketWidth: .day,
            captureStartEpochS: start - 30 * day,
            coverage: UsageSeriesCoverage(
                byCaveat: [], notes: [], runsExcludedFromActiveHour: 0,
                dataFromEpochS: start, dimensionFromEpochS: start,
                runsExcludedCreditBilled: 5
            ),
            generatedAtEpochS: start + 5 * day,
            sinceEpochS: start,
            spansCaptureBoundary: false,
            untilEpochS: start + 5 * day,
            buckets: buckets,
            groups: ["(all)"],
            pricingGaps: [],
            groupBy: nil,
            groupLabels: [:]
        )
    }

    /// A range with only credit-billed Kiro runs: no measured tokens, but
    /// derived dollars on the overall, stage, and driver rows.
    private static func kiroOnlyStageReport() -> TokenUsageStageBreakdownReport {
        var report = TokenUsageByStageFixtures.report(.unmeasured)
        let derived = derivedTwelve
        report.overall.creditDerivedUsd = [derived]
        report.overall.estimatedUsd = derived.usd
        if !report.stages.isEmpty {
            report.stages[0].measurement.creditDerivedUsd = [derived]
            report.stages[0].measurement.estimatedUsd = derived.usd
            if !report.stages[0].drivers.isEmpty {
                report.stages[0].drivers[0].measurement.creditDerivedUsd = [derived]
                report.stages[0].drivers[0].measurement.estimatedUsd = derived.usd
            }
        }
        if !report.buckets.isEmpty {
            report.buckets[0].measurement.creditDerivedUsd = [derived]
            report.buckets[0].measurement.estimatedUsd = derived.usd
        }
        return report
    }

    private static func stageReport() -> TokenUsageStageBreakdownReport {
        var report = TokenUsageByStageFixtures.report(.partial)
        report.overall.creditDerivedUsd = [derivedTwentyFive]
        report.overall.estimatedUsd = (report.overall.estimatedUsd ?? 0) + derivedTwentyFive.usd
        if let idx = report.buckets.firstIndex(where: { $0.bucket == "implementation" }) {
            report.buckets[idx].measurement.creditDerivedUsd = [derivedTwelve]
            report.buckets[idx].measurement.estimatedUsd = (report.buckets[idx].measurement.estimatedUsd ?? 0) + derivedTwelve.usd
        }
        if let stageIdx = report.stages.firstIndex(where: { $0.stage == "filed_work" }) {
            report.stages[stageIdx].measurement.creditDerivedUsd = [derivedTwelve]
            report.stages[stageIdx].measurement.estimatedUsd = (report.stages[stageIdx].measurement.estimatedUsd ?? 0) + derivedTwelve.usd
            report.stages[stageIdx].drivers.append(
                UsageStageDriverRow(
                    driver: "kiro",
                    label: "Kiro",
                    measurement: kiroOnlyMeasurement(runs: 3, derived: derivedTwelve, partial: true),
                    shareOfStageTokens: nil
                )
            )
        }
        return report
    }

    private static func wasteReport() -> TokenUsageStageBreakdownReport {
        var report = TokenUsageWasteFixtures.report(empty: false)
        report.overall.creditDerivedUsd = [derivedTwentyFive]
        report.overall.estimatedUsd = (report.overall.estimatedUsd ?? 0) + derivedTwentyFive.usd
        if var waste = report.waste {
            waste.total.creditDerivedUsd = [derivedFour]
            waste.total.estimatedUsd = (waste.total.estimatedUsd ?? 0) + derivedFour.usd
            if !waste.categories.isEmpty {
                waste.categories[0].measurement.creditDerivedUsd = [derivedFour]
                waste.categories[0].measurement.estimatedUsd = (waste.categories[0].measurement.estimatedUsd ?? 0) + derivedFour.usd
            }
            report.waste = waste
        }
        return report
    }
}
