import Foundation

extension ExperimentComparisonBuilder {
    /// Representative report data for the clear, early, incomplete, expanded,
    /// and inapplicable scenarios, rendered by the production experiment view
    /// in offscreen render tests.
    static func previewSnapshotForVerdict(_ scenario: String, isAllTime: Bool = false) -> ExperimentComparisonSnapshot {
        let early = scenario == "early"
        let incomplete = scenario == "incomplete"
        let treatmentCount: UInt64 = early ? 8 : 40
        let controlCount: UInt64 = early ? 6 : 36
        func armHealth(_ arm: String, _ count: UInt64) -> ExperimentArmHealth {
            ExperimentArmHealth(arm: arm, qualifyingEvents: count, unknownQualificationRuns: 0,
                qualifyingEventsPerDay: Double(count) / 7, windowDays: 7,
                comparisonProjection: ExperimentGateProjection(requiredPerArm: 15, unit: "families",
                    observed: count, daysRemaining: count >= 15 ? 0 : Double(15 - count) * 7 / Double(count),
                    projectedEpochS: 1_797_638_400),
                guardrailProjection: ExperimentGateProjection(requiredPerArm: 40, unit: "qualifying events",
                    observed: count, daysRemaining: count >= 40 ? 0 : Double(40 - count) * 7 / Double(count),
                    projectedEpochS: 1_797_120_000))
        }
        var overall = ExperimentCohortHealth(sampleRatio: ExperimentSampleRatio(
            treatmentFamilies: treatmentCount, controlFamilies: controlCount,
            expectedTreatmentShare: 0.5, twoSidedPValue: 0.731009, warning: false),
            arms: [armHealth("treatment", treatmentCount), armHealth("control", controlCount)], excluded: [])
        overall.verdict = ExperimentVerdict(state: early ? "too_early" : incomplete ? "no_clear_difference" : "promising",
            metric: "filed work · mean tokens / finished family", treatment: 80_000, control: 100_000,
            delta: early ? nil : -20_000, intervalLow: early ? nil : -28_000,
            intervalHigh: early ? nil : -12_000,
            treatmentMeasuredFamilies: treatmentCount, controlMeasuredFamilies: controlCount,
            detail: early ? "Need at least 15 comparison families and 15 measured families per arm."
                : incomplete ? "Incomplete token coverage (treatment: 1 run unmeasured/credit-billed, 0 families unmeasured merged, 1 run partially measured; control: 0 runs unmeasured/credit-billed, 0 families unmeasured merged, 0 runs partially measured); measured-only interval cannot establish a clear signal."
                : "Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.",
            explanation: early
                ? "Need at least 15 comparison and 15 measured families per arm for tokens per filed work finished family (currently 8/15 treatment, 6/15 control); guardrail sample 6/40 not reached."
                : incomplete
                ? "Incomplete token coverage (treatment: 1 run unmeasured/credit-billed, 0 families unmeasured merged, 1 run partially measured; control: 0 runs unmeasured/credit-billed, 0 families unmeasured merged, 0 runs partially measured) prevents establishing a clear signal: Treatment used 20k fewer tokens per filed work finished family (95% interval 12k–28k fewer); guardrail sample 36/40 not reached."
                : "Treatment used 20k fewer tokens per filed work finished family (95% interval 12k–28k fewer); guardrail sample 36/40 not reached.")
        var claude = overall
        claude.driver = "claude"
        let emptyDrivers = ["agy", "agy-3p"].map { driver in
            ExperimentCohortHealth(driver: driver, sampleRatio: ExperimentSampleRatio(
                treatmentFamilies: 0, controlFamilies: 0, expectedTreatmentShare: 0.5,
                twoSidedPValue: nil, warning: false),
                arms: ["treatment", "control"].map { arm in
                    ExperimentArmHealth(arm: arm, qualifyingEvents: 0, unknownQualificationRuns: 0,
                        qualifyingEventsPerDay: 0, windowDays: 7,
                        comparisonProjection: ExperimentGateProjection(requiredPerArm: 15, unit: "families",
                            observed: 0, notProjectedReason: "no observed rate"),
                        guardrailProjection: ExperimentGateProjection(requiredPerArm: 40, unit: "qualifying events",
                            observed: 0, notProjectedReason: "no observed rate"))
                }, excluded: [])
        }
        let stage = "filed_work"
        func metrics(_ count: UInt64, _ tokens: Double) -> FamilyOutcomeMetrics {
            FamilyOutcomeMetrics(families: count, enrolledFamilies: count, qualifyingFamilies: count,
                affectedStageRuns: AffectedStageRunStats(stage: stage, runs: count, runsMeasured: count,
                    meanTokensPerRun: tokens, medianTokensPerRun: tokens),
                mergedFamilies: count, tokensPerMergedFamily: tokens)
        }
        let treatment = metrics(treatmentCount, 80_000)
        let control = metrics(controlCount, 100_000)
        let key = "claude_lean_environment_v2"
        var outcomes = ExperimentOutcomes(primaryStage: stage, experiment: key, applicableDrivers: ["claude"],
            arms: [ArmOutcomes(arm: "treatment", outcomes: treatment,
                byDriver: [DriverOutcomes(driver: "claude", outcomes: treatment)]),
                ArmOutcomes(arm: "control", outcomes: control,
                byDriver: [DriverOutcomes(driver: "claude", outcomes: control)])],
            comparable: !early, minComparableFamilies: 15,
            notComparableReason: early ? "Need 15 families per arm" : nil,
            deltas: early ? nil : ExperimentOutcomeDeltas(tokensPerMergedFamily: -20_000,
                affectedStageRuns: AffectedStageRunDeltas(meanTokensPerRun: -20_000)))
        outcomes.health = ExperimentHealth(overall: overall,
            byDriver: scenario == "inapplicable" ? emptyDrivers + [claude] : [claude])
        return buildExperiment(key: key, usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(masterSwitchOn: true,
                experiments: [ExperimentListEntry(key: key, state: "split")], outcomes: outcomes), estimateUsd: false,
            isAllTime: isAllTime)
    }
}
