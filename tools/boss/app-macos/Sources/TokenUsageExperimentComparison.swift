import Foundation

/// Which experiment the Experiments tab is comparing.
enum ExperimentComparisonTarget: Hashable, Identifiable, Sendable {
    case experiment(String)
    /// The dedicated Sol/Astra Codex comparison (`boss cost sol`), adapted
    /// into the same comparison card.
    case sol

    static let solTitle = "Sol vs Astra (Codex)"

    var id: String {
        switch self {
        case .experiment(let key): return "exp:\(key)"
        case .sol: return "sol"
        }
    }

    var experimentKey: String? {
        switch self {
        case .experiment(let key): return key
        case .sol: return nil
        }
    }

    var displayName: String {
        switch self {
        case .experiment(let key): return key
        case .sol: return Self.solTitle
        }
    }
}

struct ExperimentPickerOption: Identifiable, Hashable, Sendable {
    var target: ExperimentComparisonTarget
    var label: String

    var id: String { target.id }
}

enum ExperimentStateTone: Equatable, Sendable {
    case active
    case inactive
    case warning
}

struct ExperimentExcludedCounts: Equatable, Sendable {
    var stopped: UInt64
    var notEnrolled: UInt64
    var notRecorded: UInt64
    var mixed: UInt64
}

struct ExperimentComparisonRow: Identifiable, Equatable, Sendable {
    var id: String
    var metric: String
    var detail: String?
    var treatment: TokenUsageFormatter.Figure
    var control: TokenUsageFormatter.Figure
    var delta: TokenUsageFormatter.Figure?
    var treatmentDrillDownArm: String?
    var controlDrillDownArm: String?
}

struct ExperimentDriverComparison: Identifiable, Equatable, Sendable {
    var driver: String
    var label: String
    var treatmentFamilies: UInt64
    var controlFamilies: UInt64
    var rows: [ExperimentComparisonRow]

    var id: String { driver }
}

struct ExperimentComparisonSnapshot: Equatable, Sendable {
    var target: ExperimentComparisonTarget
    var title: String
    var treatmentColumnTitle: String
    var controlColumnTitle: String
    var stateLabel: String
    var stateTone: ExperimentStateTone
    var masterSwitchOff: Bool
    var treatmentFamilies: UInt64?
    var controlFamilies: UInt64?
    var excluded: ExperimentExcludedCounts?
    var excludedNotApplicableReason: String? = nil
    var usageSubtitle: String
    var usageRows: [ExperimentComparisonRow]
    var usageWarnings: [String]
    var outcomeSubtitle: String
    var outcomeRows: [ExperimentComparisonRow]
    var comparable: Bool
    var showDeltaColumn: Bool
    var notComparableReason: String?
    var supportsDriverSplit: Bool
    var driverBreakdowns: [ExperimentDriverComparison]
    var supportsOverTimeTrend: Bool
    var notes: [String]
}

/// Pure navigation state transitions from the Experiments tab to Breakdown and
/// Over time, separated from SwiftUI view state so they can be unit tested.
struct ExperimentDrillDownState: Equatable, Sendable {
    var tab: TokenUsageTab
    var selectedExperiment: String
    var groupPrimary: UsageDimension?
    var groupSecondary: UsageDimension?
    var selectedFilterValues: [UsageDimension: Set<String>]
}

enum ExperimentNavigation {
    static func comparisonTarget(afterSelecting experiment: String?, current: ExperimentComparisonTarget?) -> ExperimentComparisonTarget? {
        current == .sol ? .sol : experiment.map(ExperimentComparisonTarget.experiment)
    }

    /// Clicking a usage cell opens Breakdown filtered to that arm with the
    /// experiment selected.
    static func drillDownToBreakdown(experiment: String, arm: String) -> ExperimentDrillDownState {
        ExperimentDrillDownState(
            tab: .breakdown,
            selectedExperiment: experiment,
            groupPrimary: nil,
            groupSecondary: nil,
            selectedFilterValues: [.experimentArm: [arm]]
        )
    }

    /// Jumping to Over time groups by `experiment_arm` for the selected
    /// experiment, clearing any single-arm filter so both arms plot together.
    static func jumpToOverTime(
        experiment: String,
        existingFilters: [UsageDimension: Set<String>]
    ) -> ExperimentDrillDownState {
        ExperimentDrillDownState(
            tab: .overTime,
            selectedExperiment: experiment,
            groupPrimary: .experimentArm,
            groupSecondary: nil,
            selectedFilterValues: TokenUsageTree.filtersAfterExperimentChange(existingFilters)
        )
    }
}

// MARK: - Formatting helpers for experiment outcomes and deltas

extension TokenUsageFormatter {
    /// Format a rate in `[0, 1]` as a percentage (`75.0%`) with optional
    /// numerator/denominator annotation (`3/4`). `nil` stays unknown, never `0%`.
    static func ratePercent(
        _ value: Double?,
        numerator: UInt64? = nil,
        denominator: UInt64? = nil,
        unknownReason: String = "unknown"
    ) -> Figure {
        guard let value else {
            return .unknown(unknownReason)
        }
        let annotation: String?
        if let numerator, let denominator {
            annotation = "(\(numerator)/\(denominator))"
        } else {
            annotation = nil
        }
        return .known(String(format: "%.1f%%", value * 100.0), annotation: annotation)
    }

    /// Format a non-negative per-family or per-PR average (`0.40`) with an
    /// optional count annotation. `nil` stays unknown, never `0.00`.
    static func averageRatio(
        _ value: Double?,
        annotation: String? = nil,
        unknownReason: String = "unknown"
    ) -> Figure {
        guard let value else {
            return .unknown(unknownReason)
        }
        return .known(String(format: "%.2f", value), annotation: annotation)
    }

    /// Format a rounded token mean (e.g. `tokens_per_merged_family`) with an
    /// optional unmeasured-families annotation. `nil` stays unknown, never `0`.
    static func tokensPerFamily(
        _ value: Double?,
        unmeasuredMerged: UInt64 = 0,
        unknownReason: String = "unknown"
    ) -> Figure {
        guard let value else {
            if unmeasuredMerged > 0 {
                return .unknown("\(unmeasuredMerged) merged unmeasured")
            }
            return .unknown(unknownReason)
        }
        let annotation = unmeasuredMerged > 0 ? "(\(unmeasuredMerged) unmeasured)" : nil
        return .known(grouped(Int64(value.rounded())), annotation: annotation)
    }

    /// Format CI-fix loops mean + optional median (`0.40 (med 0.0)`).
    static func ciFixLoops(
        mean: Double?,
        median: Double?,
        unknownReason: String = "unknown"
    ) -> Figure {
        guard let mean else {
            return .unknown(unknownReason)
        }
        let annotation = median.map { String(format: "med %.1f", $0) }
        return .known(String(format: "%.2f", mean), annotation: annotation)
    }

    /// Format a non-negative duration in seconds (matching `boss cost experiment`).
    static func durationSeconds(_ value: Double?, unknownReason: String = "unknown") -> Figure {
        guard let value, value >= 0 else {
            return .unknown(unknownReason)
        }
        return .known(unsignedDurationSeconds(UInt64(value.rounded())))
    }

    /// Combine engine-computed median and max peak context into one cell for
    /// the Usage comparison table. `nil` stays unknown, never zero.
    static func peakContextMedianMax(_ calls: CallStats) -> Figure {
        guard calls.medianPeakContext != nil || calls.maxPeakContext != nil else {
            return .unknown("not recorded")
        }
        let medText = calls.medianPeakContext.map { grouped(Int64($0.rounded())) } ?? "—"
        let maxText = calls.maxPeakContext.map(grouped) ?? "—"
        let runNote = calls.runsWithPeakContext == 1 ? "1 run" : "\(calls.runsWithPeakContext) runs"
        return .known("\(medText) / \(maxText)", annotation: runNote)
    }

    /// Signed percentage-point delta (`+10.0 pp`, `-5.0 pp`, `0.0 pp`).
    static func signedPercentagePointDelta(_ value: Double?) -> Figure {
        guard let value else { return .unknown("unknown") }
        let pp = value * 100.0
        let text = abs(pp) < 0.05 ? "0.0 pp" : String(format: "%+.1f pp", pp)
        return .known(text)
    }

    /// Signed two-decimal ratio delta (`-0.20`, `+0.50`, `0.00`).
    static func signedAverageDelta(_ value: Double?) -> Figure {
        guard let value else { return .unknown("unknown") }
        let text = abs(value) < 0.005 ? "0.00" : String(format: "%+.2f", value)
        return .known(text)
    }

    /// Signed grouped token delta (`-5,000`, `+1,200`, `0`).
    static func signedTokenDelta(_ value: Double?) -> Figure {
        guard let value else { return .unknown("unknown") }
        let rounded = Int64(value.rounded())
        if rounded == 0 {
            return .known("0")
        }
        let sign = rounded > 0 ? "+" : "-"
        let magnitude = rounded == Int64.min ? Int64.max : abs(rounded)
        return .known("\(sign)\(grouped(magnitude))")
    }

    /// Signed duration delta in seconds (`-15m`, `+1h 5m`, `0s`).
    static func signedDurationSecondsDelta(_ value: Double?) -> Figure {
        guard let value else { return .unknown("unknown") }
        let rounded = Int64(value.rounded())
        if rounded == 0 {
            return .known("0s")
        }
        let sign = rounded > 0 ? "+" : "-"
        let magnitude = rounded == Int64.min ? UInt64(Int64.max) : UInt64(abs(rounded))
        return .known("\(sign)\(unsignedDurationSeconds(magnitude))")
    }

    static func experimentStateDescription(_ entry: ExperimentListEntry?, masterSwitchOn: Bool) -> (String, ExperimentStateTone) {
        guard let entry else {
            return ("not registered (historical runs)", .inactive)
        }
        var parts: [String] = []
        let tone: ExperimentStateTone
        switch entry.state {
        case "split":
            parts.append("split (50/50)")
            tone = masterSwitchOn ? .active : .warning
        case "all":
            parts.append("all (100% treated)")
            tone = masterSwitchOn ? .active : .warning
        case "waiting":
            let waiting = entry.waitingOn.isEmpty ? "required flags" : entry.waitingOn.joined(separator: ", ")
            parts.append("waiting on \(waiting)")
            tone = .warning
        case "held":
            let holder = entry.heldBy ?? "another experiment"
            parts.append("held by \(holder)")
            tone = .warning
        case "off":
            parts.append("off")
            tone = .inactive
        default:
            parts.append(entry.state)
            tone = .inactive
        }
        if let lane = entry.lane, !lane.isEmpty {
            parts.append("lane \(lane)")
        } else {
            parts.append("no lane")
        }
        return (parts.joined(separator: " · "), tone)
    }

    static func experimentDriverLabel(_ slug: String) -> String {
        if slug == "unknown" || slug.isEmpty {
            return "Not recorded"
        }
        return driverLabel(slug)
    }
}

// MARK: - Comparison builder & Sol/Astra adapter

enum ExperimentComparisonBuilder {
    /// Picker options for the Experiments tab: registered experiments in
    /// registration order, followed by any observed retired keys, followed by
    /// the Sol/Astra adapter entry.
    static func pickerOptions(
        registered: [ExperimentListEntry],
        observed: [UsageObservedExperiment]
    ) -> [ExperimentPickerOption] {
        var options: [ExperimentPickerOption] = []
        var seen = Set<String>()
        for entry in registered {
            seen.insert(entry.key)
            options.append(ExperimentPickerOption(
                target: .experiment(entry.key),
                label: "\(entry.key) (\(entry.state))"
            ))
        }
        for obs in observed.sorted(by: { $0.experiment < $1.experiment }) where !seen.contains(obs.experiment) {
            seen.insert(obs.experiment)
            options.append(ExperimentPickerOption(
                target: .experiment(obs.experiment),
                label: "\(obs.experiment) (historical)"
            ))
        }
        options.append(ExperimentPickerOption(
            target: .sol,
            label: ExperimentComparisonTarget.solTitle
        ))
        return options
    }

    /// Build a comparison view model for a registered or historical experiment
    /// from the engine's arm-grouped `TokenUsageRowsReport` and
    /// `ExperimentOutcomesReport`. Never computes ratios or deltas in Swift.
    static func buildExperiment(
        key: String,
        usageReport: TokenUsageRowsReport?,
        outcomesReport: ExperimentOutcomesReport?,
        estimateUsd: Bool
    ) -> ExperimentComparisonSnapshot {
        let entry = outcomesReport?.experiments.first(where: { $0.key == key })
        let masterSwitchOn = outcomesReport?.masterSwitchOn ?? true
        let (stateLabel, stateTone) = TokenUsageFormatter.experimentStateDescription(
            entry,
            masterSwitchOn: masterSwitchOn
        )

        let outcomes = outcomesReport?.outcomes
        let matchedOutcomes = outcomes?.experiment == key ? outcomes : nil
        let treatmentOutcomeArm = matchedOutcomes?.arms.first(where: { $0.arm == "treatment" })
        let controlOutcomeArm = matchedOutcomes?.arms.first(where: { $0.arm == "control" })
        let treatmentMetrics = treatmentOutcomeArm?.outcomes
        let controlMetrics = controlOutcomeArm?.outcomes

        let usage = buildUsageRows(
            key: key,
            usageReport: usageReport,
            estimateUsd: estimateUsd
        )

        let comparable = matchedOutcomes?.comparable ?? false
        let deltas = comparable ? matchedOutcomes?.deltas : nil
        let outcomeRows = buildOutcomeRows(
            treatment: treatmentMetrics,
            control: controlMetrics,
            deltas: deltas
        )

        let driverBreakdowns = buildDriverBreakdowns(
            treatment: treatmentOutcomeArm?.byDriver ?? [],
            control: controlOutcomeArm?.byDriver ?? []
        )

        let excluded: ExperimentExcludedCounts? = matchedOutcomes.map {
            ExperimentExcludedCounts(
                stopped: $0.stoppedFamilies,
                notEnrolled: $0.notEnrolledFamilies,
                notRecorded: $0.notRecordedFamilies,
                mixed: $0.mixedFamilies
            )
        }

        let notComparableReason: String?
        if matchedOutcomes != nil, !comparable {
            notComparableReason = matchedOutcomes?.notComparableReason
                ?? "Sample size threshold not reached."
        } else {
            notComparableReason = nil
        }

        return ExperimentComparisonSnapshot(
            target: .experiment(key),
            title: key,
            treatmentColumnTitle: "Treatment",
            controlColumnTitle: "Control",
            stateLabel: stateLabel,
            stateTone: stateTone,
            masterSwitchOff: outcomesReport != nil && !masterSwitchOn,
            treatmentFamilies: treatmentMetrics?.families,
            controlFamilies: controlMetrics?.families,
            excluded: excluded,
            excludedNotApplicableReason: nil,
            usageSubtitle: "Window-scoped usage grouped by experiment arm. Click a Treatment or Control cell to inspect those runs in Breakdown.",
            usageRows: usage.rows,
            usageWarnings: usage.warnings,
            outcomeSubtitle: "Per-family outcomes from first launch to merge over the selected time range.",
            outcomeRows: outcomeRows,
            comparable: comparable,
            showDeltaColumn: deltas != nil,
            notComparableReason: notComparableReason,
            supportsDriverSplit: true,
            driverBreakdowns: driverBreakdowns,
            supportsOverTimeTrend: true,
            notes: matchedOutcomes?.notes ?? []
        )
    }

    /// Adapt `SolComparisonReport` (`boss cost sol`) into the same comparison
    /// card. Figures not tracked by the Sol ledger stay unknown (never zero).
    static func buildSolComparison(
        report: SolComparisonReport,
        isAllTime: Bool = false
    ) -> ExperimentComparisonSnapshot {
        let sol = report.arms.first(where: { $0.arm == "sol" })
        let astra = report.arms.first(where: { $0.arm == "astra" })

        let solUsageFamilies: TokenUsageFormatter.Figure = sol.map { .known(TokenUsageFormatter.grouped(Int64($0.prs))) } ?? .unknown("no data")
        let astraUsageFamilies: TokenUsageFormatter.Figure = astra.map { .known(TokenUsageFormatter.grouped(Int64($0.prs))) } ?? .unknown("no data")

        let solRuns: TokenUsageFormatter.Figure = sol.map { arm in
            .known(TokenUsageFormatter.runsRatio(
                measured: arm.mergedPrCost.runsMeasured,
                total: arm.mergedPrCost.runsTotal
            ), annotation: "merged PRs")
        } ?? .unknown("no data")
        let astraRuns: TokenUsageFormatter.Figure = astra.map { arm in
            .known(TokenUsageFormatter.runsRatio(
                measured: arm.mergedPrCost.runsMeasured,
                total: arm.mergedPrCost.runsTotal
            ), annotation: "merged PRs")
        } ?? .unknown("no data")

        let solTokens: TokenUsageFormatter.Figure = sol.map {
            TokenUsageFormatter.measurementTotal($0.mergedPrCost, containsGross: true)
        } ?? .unknown("no data")
        let astraTokens: TokenUsageFormatter.Figure = astra.map {
            TokenUsageFormatter.measurementTotal($0.mergedPrCost, containsGross: true)
        } ?? .unknown("no data")

        let notTracked = TokenUsageFormatter.Figure.unknown("not recorded")
        let familiesDetail = isAllTime
            ? "All enrolled PR families across all time"
            : "PR families whose first launch is in the selected range"

        let usageRows: [ExperimentComparisonRow] = [
            ExperimentComparisonRow(
                id: "usage-families",
                metric: "Families",
                detail: familiesDetail,
                treatment: solUsageFamilies,
                control: astraUsageFamilies
            ),
            ExperimentComparisonRow(
                id: "usage-runs",
                metric: "Runs",
                detail: "Measured/total runs across merged PR families",
                treatment: solRuns,
                control: astraRuns
            ),
            ExperimentComparisonRow(
                id: "usage-tokens",
                metric: "Tokens",
                detail: "All recorded runs of merged PR families (Codex gross input)",
                treatment: solTokens,
                control: astraTokens
            ),
            ExperimentComparisonRow(
                id: "usage-turns-per-run",
                metric: "Turns per run",
                treatment: sol.map { TokenUsageFormatter.roundsPerRun($0.calls) } ?? notTracked,
                control: astra.map { TokenUsageFormatter.roundsPerRun($0.calls) } ?? notTracked
            ),
            ExperimentComparisonRow(
                id: "usage-tokens-per-turn",
                metric: "Tokens per turn",
                treatment: sol.map { TokenUsageFormatter.tokensPerRound($0.calls) } ?? notTracked,
                control: astra.map { TokenUsageFormatter.tokensPerRound($0.calls) } ?? notTracked
            ),
            ExperimentComparisonRow(
                id: "usage-compacted",
                metric: "Runs that actually compacted",
                treatment: sol.map { TokenUsageFormatter.compactedRuns($0.calls) } ?? notTracked,
                control: astra.map { TokenUsageFormatter.compactedRuns($0.calls) } ?? notTracked
            ),
            ExperimentComparisonRow(
                id: "usage-peak-context",
                metric: "Peak context (median / max)",
                treatment: sol.map { TokenUsageFormatter.peakContextMedianMax($0.calls) } ?? notTracked,
                control: astra.map { TokenUsageFormatter.peakContextMedianMax($0.calls) } ?? notTracked
            ),
        ]

        let outcomeRows: [ExperimentComparisonRow] = [
            ExperimentComparisonRow(
                id: "outcome-tokens-per-family",
                metric: "Tokens per finished family",
                detail: "Mean tokens over fully measured merged PR families (revisions included)",
                treatment: TokenUsageFormatter.tokensPerFamily(
                    sol?.tokensPerMergedPr,
                    unmeasuredMerged: sol?.mergedPrsTokensUnmeasured ?? 0,
                    unknownReason: "no fully measured merged PRs"
                ),
                control: TokenUsageFormatter.tokensPerFamily(
                    astra?.tokensPerMergedPr,
                    unmeasuredMerged: astra?.mergedPrsTokensUnmeasured ?? 0,
                    unknownReason: "no fully measured merged PRs"
                )
            ),
            ExperimentComparisonRow(
                id: "outcome-merge-rate",
                metric: "Merge rate",
                treatment: TokenUsageFormatter.ratePercent(
                    sol?.mergeRate,
                    numerator: sol?.mergedPrs,
                    denominator: sol?.prs,
                    unknownReason: "no PRs"
                ),
                control: TokenUsageFormatter.ratePercent(
                    astra?.mergeRate,
                    numerator: astra?.mergedPrs,
                    denominator: astra?.prs,
                    unknownReason: "no PRs"
                )
            ),
            ExperimentComparisonRow(
                id: "outcome-revisions-per-family",
                metric: "Revisions per family",
                treatment: TokenUsageFormatter.averageRatio(sol?.outcomes?.revisionsPerFamily),
                control: TokenUsageFormatter.averageRatio(astra?.outcomes?.revisionsPerFamily)
            ),
            ExperimentComparisonRow(
                id: "outcome-revisions-per-merged",
                metric: "Revisions per merged PR",
                treatment: TokenUsageFormatter.averageRatio(
                    sol?.revisionsPerMergedPr,
                    annotation: sol.map { "\($0.revisionsBeforeMerge) rev" },
                    unknownReason: "no merged PRs"
                ),
                control: TokenUsageFormatter.averageRatio(
                    astra?.revisionsPerMergedPr,
                    annotation: astra.map { "\($0.revisionsBeforeMerge) rev" },
                    unknownReason: "no merged PRs"
                )
            ),
            ExperimentComparisonRow(
                id: "outcome-review-findings",
                metric: "Review findings per PR",
                treatment: TokenUsageFormatter.averageRatio(
                    sol?.findingsPerPr,
                    annotation: sol.map { "\($0.reviewFindings) total" },
                    unknownReason: "no PRs"
                ),
                control: TokenUsageFormatter.averageRatio(
                    astra?.findingsPerPr,
                    annotation: astra.map { "\($0.reviewFindings) total" },
                    unknownReason: "no PRs"
                )
            ),
            ExperimentComparisonRow(
                id: "outcome-ci-fix-loops",
                metric: "CI-fix loops per family",
                treatment: TokenUsageFormatter.ciFixLoops(mean: sol?.outcomes?.ciFixLoopsPerFamily, median: sol?.outcomes?.medianCiFixLoopsPerFamily),
                control: TokenUsageFormatter.ciFixLoops(mean: astra?.outcomes?.ciFixLoopsPerFamily, median: astra?.outcomes?.medianCiFixLoopsPerFamily)
            ),
            ExperimentComparisonRow(
                id: "outcome-first-ci",
                metric: "First-attempt CI pass rate",
                treatment: TokenUsageFormatter.ratePercent(
                    sol?.firstAttemptCiPassRate,
                    numerator: sol?.firstAttemptCiPasses,
                    denominator: sol?.ciObservedPrs,
                    unknownReason: "no CI observed"
                ),
                control: TokenUsageFormatter.ratePercent(
                    astra?.firstAttemptCiPassRate,
                    numerator: astra?.firstAttemptCiPasses,
                    denominator: astra?.ciObservedPrs,
                    unknownReason: "no CI observed"
                )
            ),
            ExperimentComparisonRow(
                id: "outcome-time-to-merge",
                metric: "Median time to merge",
                treatment: TokenUsageFormatter.durationSeconds(sol?.outcomes?.medianTimeToMergeSecs),
                control: TokenUsageFormatter.durationSeconds(astra?.outcomes?.medianTimeToMergeSecs)
            ),
        ]

        let usageWarnings = [
            "Sol vs Astra follows the original eligible family assignment, including retries in the other model. Usage covers enrolled runs; token totals cover merged families. Breakdown and Over time group registered experiments."
        ]
        let driverBreakdowns = buildDriverBreakdowns(
            treatment: sol?.byDriver ?? [],
            control: astra?.byDriver ?? []
        )
        let usageSubtitle = isAllTime
            ? "Merged PR family runs and tokens across all time from the Sol ledger."
            : "Merged PR family runs and tokens for families whose first launch is in the selected range."
        let outcomeSubtitle = isAllTime
            ? "All-time PR outcomes from the Sol comparison ledger."
            : "PR outcomes for families whose first launch is in the selected range."
        let excludedReason = report.excludedNotApplicableReason
            ?? "Sol/Astra enrols every eligible Codex family in its first assigned arm and keeps later retries in that arm (no stopped or mixed exclusions)."

        return ExperimentComparisonSnapshot(
            target: .sol,
            title: ExperimentComparisonTarget.solTitle,
            treatmentColumnTitle: "Sol (Treatment)",
            controlColumnTitle: "Astra (Control)",
            stateLabel: "Codex traffic split",
            stateTone: .active,
            masterSwitchOff: false,
            treatmentFamilies: sol?.prs,
            controlFamilies: astra?.prs,
            excluded: nil,
            excludedNotApplicableReason: excludedReason,
            usageSubtitle: usageSubtitle,
            usageRows: usageRows,
            usageWarnings: usageWarnings,
            outcomeSubtitle: outcomeSubtitle,
            outcomeRows: outcomeRows,
            comparable: false,
            showDeltaColumn: false,
            notComparableReason: nil,
            supportsDriverSplit: true,
            driverBreakdowns: driverBreakdowns,
            supportsOverTimeTrend: false,
            notes: report.notes
        )
    }

    // MARK: - Usage section

    private static func buildUsageRows(
        key: String,
        usageReport: TokenUsageRowsReport?,
        estimateUsd: Bool
    ) -> (rows: [ExperimentComparisonRow], warnings: [String]) {
        guard let usageReport else {
            let pending = TokenUsageFormatter.Figure.unknown("loading")
            return (
                rows: [
                    ExperimentComparisonRow(id: "usage-families", metric: "Families", treatment: pending, control: pending),
                    ExperimentComparisonRow(id: "usage-runs", metric: "Runs", treatment: pending, control: pending),
                    ExperimentComparisonRow(id: "usage-tokens", metric: "Tokens", treatment: pending, control: pending),
                    ExperimentComparisonRow(id: "usage-turns-per-run", metric: "Turns per run", treatment: pending, control: pending),
                    ExperimentComparisonRow(id: "usage-tokens-per-turn", metric: "Tokens per turn", treatment: pending, control: pending),
                    ExperimentComparisonRow(id: "usage-compacted", metric: "Runs that actually compacted", treatment: pending, control: pending),
                    ExperimentComparisonRow(id: "usage-peak-context", metric: "Peak context (median / max)", treatment: pending, control: pending),
                ],
                warnings: []
            )
        }

        let observed = usageReport.observedExperiments.first(where: { $0.experiment == key })
        let obsTreatment = observed?.arms.first(where: { $0.arm == "treatment" })
        let obsControl = observed?.arms.first(where: { $0.arm == "control" })

        let treatmentGroup = armGroup(named: "treatment", in: usageReport)
        let controlGroup = armGroup(named: "control", in: usageReport)

        let spansCapture = usageReport.spansCaptureBoundary
        let treatmentNodes = treatmentGroup.map { TokenUsageTree.build(singleGroupReport(usageReport, group: $0)) } ?? []
        let controlNodes = controlGroup.map { TokenUsageTree.build(singleGroupReport(usageReport, group: $0)) } ?? []

        let treatmentCanDrill = treatmentGroup != nil || (obsTreatment?.runs ?? 0) > 0
        let controlCanDrill = controlGroup != nil || (obsControl?.runs ?? 0) > 0
        let treatmentArmTag = treatmentCanDrill ? "treatment" : nil
        let controlArmTag = controlCanDrill ? "control" : nil

        let treatmentFamilies = TokenUsageFormatter.Figure.known(
            TokenUsageFormatter.grouped(Int64(obsTreatment?.families ?? 0))
        )
        let controlFamilies = TokenUsageFormatter.Figure.known(
            TokenUsageFormatter.grouped(Int64(obsControl?.families ?? 0))
        )

        let treatmentRuns = observedRunsFigure(observed: obsTreatment, group: treatmentGroup)
        let controlRuns = observedRunsFigure(observed: obsControl, group: controlGroup)

        let treatmentTokens = groupTokensFigure(
            group: treatmentGroup,
            nodes: treatmentNodes,
            spansCaptureBoundary: spansCapture
        )
        let controlTokens = groupTokensFigure(
            group: controlGroup,
            nodes: controlNodes,
            spansCaptureBoundary: spansCapture
        )

        let noRuns = TokenUsageFormatter.Figure.unknown("no runs")

        var rows: [ExperimentComparisonRow] = [
            ExperimentComparisonRow(
                id: "usage-families",
                metric: "Families",
                detail: "Distinct launch families observed in this window",
                treatment: treatmentFamilies,
                control: controlFamilies,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
            ExperimentComparisonRow(
                id: "usage-runs",
                metric: "Runs",
                detail: "Observed runs in this window",
                treatment: treatmentRuns,
                control: controlRuns,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
            ExperimentComparisonRow(
                id: "usage-tokens",
                metric: "Tokens",
                treatment: treatmentTokens,
                control: controlTokens,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
            ExperimentComparisonRow(
                id: "usage-turns-per-run",
                metric: "Turns per run",
                treatment: treatmentGroup.map { TokenUsageFormatter.roundsPerRun($0.calls) } ?? noRuns,
                control: controlGroup.map { TokenUsageFormatter.roundsPerRun($0.calls) } ?? noRuns,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
            ExperimentComparisonRow(
                id: "usage-tokens-per-turn",
                metric: "Tokens per turn",
                treatment: treatmentGroup.map { TokenUsageFormatter.tokensPerRound($0.calls) } ?? noRuns,
                control: controlGroup.map { TokenUsageFormatter.tokensPerRound($0.calls) } ?? noRuns,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
            ExperimentComparisonRow(
                id: "usage-compacted",
                metric: "Runs that actually compacted",
                treatment: treatmentGroup.map { TokenUsageFormatter.compactedRuns($0.calls) } ?? noRuns,
                control: controlGroup.map { TokenUsageFormatter.compactedRuns($0.calls) } ?? noRuns,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
            ExperimentComparisonRow(
                id: "usage-peak-context",
                metric: "Peak context (median / max)",
                treatment: treatmentGroup.map { TokenUsageFormatter.peakContextMedianMax($0.calls) } ?? noRuns,
                control: controlGroup.map { TokenUsageFormatter.peakContextMedianMax($0.calls) } ?? noRuns,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ),
        ]

        if estimateUsd {
            let tUsd = groupUsdFigure(group: treatmentGroup, nodes: treatmentNodes)
            let cUsd = groupUsdFigure(group: controlGroup, nodes: controlNodes)
            rows.append(ExperimentComparisonRow(
                id: "usage-est-usd",
                metric: "Estimated USD",
                detail: "Estimate against rate table, not billing truth",
                treatment: tUsd,
                control: cUsd,
                treatmentDrillDownArm: treatmentArmTag,
                controlDrillDownArm: controlArmTag
            ))
        }

        var warnings: [String] = []
        if usageReport.spansCaptureBoundary {
            let floorDate = TokenUsageFormatter.utcDateString(epochS: usageReport.captureStartEpochS)
            warnings.append("Totals are a floor: runs before \(floorDate) have no token data.")
        }
        if let capped = usageReport.coverage.notes.first(where: { $0.code == "experiment_comparison_capped" }) {
            warnings.append(capped.detail)
        } else if usageReport.truncated {
            warnings.append("More than \(usageReport.runCap) runs matched; only the most recent are included in the usage comparison.")
        }
        let allArmNodes = treatmentNodes + controlNodes
        if TokenUsageTree.mixesInputConventions(allArmNodes) {
            warnings.append("Totals mix net and gross input; Codex input already includes cache reads, so totals across drivers are not directly comparable.")
        }

        return (rows, warnings)
    }

    private static func armGroup(named arm: String, in report: TokenUsageRowsReport) -> UsageGroup? {
        report.groups.first { group in
            group.key.count == 1
                && group.key[0].dimension == .experimentArm
                && group.key[0].value == arm
        }
    }

    private static func singleGroupReport(_ report: TokenUsageRowsReport, group: UsageGroup) -> TokenUsageRowsReport {
        var copy = report
        copy.groups = [group]
        copy.tasks = []
        copy.taskless = []
        return copy
    }

    private static func observedRunsFigure(
        observed: UsageExperimentArm?,
        group: UsageGroup?
    ) -> TokenUsageFormatter.Figure {
        let count = observed?.runs ?? 0
        if let group, group.measurement.runsUnmeasured > 0 {
            return .known(
                TokenUsageFormatter.grouped(Int64(count)),
                annotation: "(\(group.measurement.runsMeasured)/\(group.measurement.runsTotal) measured)"
            )
        }
        return .known(TokenUsageFormatter.grouped(Int64(count)))
    }

    private static func groupTokensFigure(
        group: UsageGroup?,
        nodes: [TokenUsageTableNode],
        spansCaptureBoundary: Bool
    ) -> TokenUsageFormatter.Figure {
        guard let group else {
            return .unknown("no runs")
        }
        return TokenUsageFormatter.measurementTotal(
            group.measurement,
            spansCaptureBoundary: spansCaptureBoundary,
            containsGross: TokenUsageTree.containsGrossInput(nodes),
            dominantCaveat: nodes.first?.dominantCaveat
        )
    }

    private static func groupUsdFigure(
        group: UsageGroup?,
        nodes: [TokenUsageTableNode]
    ) -> TokenUsageFormatter.Figure {
        guard let group else {
            return .unknown("no runs")
        }
        return TokenUsageFormatter.usd(
            estimated: group.measurement.estimatedUsd,
            partial: group.measurement.estimatedUsdPartial,
            unpriceableCause: nodes.first?.unpriceableCause
        ) ?? .unknown("unpriceable")
    }

    // MARK: - Outcome section

    private static func buildOutcomeRows(
        treatment: FamilyOutcomeMetrics?,
        control: FamilyOutcomeMetrics?,
        deltas: ExperimentOutcomeDeltas?
    ) -> [ExperimentComparisonRow] {
        let hasDeltas = deltas != nil
        let noData = "no families"
        let noMerged = "no merged families"
        let noCi = "no CI observed"

        return [
            ExperimentComparisonRow(
                id: "outcome-tokens-per-family",
                metric: "Tokens per finished family",
                detail: "Mean tokens over fully measured merged families (revisions included)",
                treatment: TokenUsageFormatter.tokensPerFamily(
                    treatment?.tokensPerMergedFamily,
                    unmeasuredMerged: treatment?.mergedFamiliesTokensUnmeasured ?? 0,
                    unknownReason: noMerged
                ),
                control: TokenUsageFormatter.tokensPerFamily(
                    control?.tokensPerMergedFamily,
                    unmeasuredMerged: control?.mergedFamiliesTokensUnmeasured ?? 0,
                    unknownReason: noMerged
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedTokenDelta(deltas?.tokensPerMergedFamily) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-merge-rate",
                metric: "Merge rate",
                treatment: TokenUsageFormatter.ratePercent(
                    treatment?.mergeRate,
                    numerator: treatment?.mergedFamilies,
                    denominator: treatment?.families,
                    unknownReason: noData
                ),
                control: TokenUsageFormatter.ratePercent(
                    control?.mergeRate,
                    numerator: control?.mergedFamilies,
                    denominator: control?.families,
                    unknownReason: noData
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedPercentagePointDelta(deltas?.mergeRate) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-revisions-per-family",
                metric: "Revisions per family",
                detail: "Mean revisions across all families (open and merged)",
                treatment: TokenUsageFormatter.averageRatio(
                    treatment?.revisionsPerFamily,
                    annotation: treatment.map { "\($0.revisions) rev" },
                    unknownReason: noData
                ),
                control: TokenUsageFormatter.averageRatio(
                    control?.revisionsPerFamily,
                    annotation: control.map { "\($0.revisions) rev" },
                    unknownReason: noData
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.revisionsPerFamily) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-revisions-per-merged",
                metric: "Revisions per merged PR",
                treatment: TokenUsageFormatter.averageRatio(
                    treatment?.revisionsPerMergedPr,
                    annotation: treatment.map { "\($0.revisionsBeforeMerge) rev" },
                    unknownReason: noMerged
                ),
                control: TokenUsageFormatter.averageRatio(
                    control?.revisionsPerMergedPr,
                    annotation: control.map { "\($0.revisionsBeforeMerge) rev" },
                    unknownReason: noMerged
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.revisionsPerMergedPr) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-review-findings",
                metric: "Review findings per PR",
                treatment: TokenUsageFormatter.averageRatio(
                    treatment?.reviewFindingsPerPr,
                    annotation: treatment.map { "\($0.reviewFindings) total" },
                    unknownReason: noData
                ),
                control: TokenUsageFormatter.averageRatio(
                    control?.reviewFindingsPerPr,
                    annotation: control.map { "\($0.reviewFindings) total" },
                    unknownReason: noData
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.reviewFindingsPerPr) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-review-batches",
                metric: "Review batches per PR",
                treatment: TokenUsageFormatter.averageRatio(
                    treatment?.reviewBatchesPerPr,
                    annotation: treatment.map { "\($0.reviewBatches) total" },
                    unknownReason: noData
                ),
                control: TokenUsageFormatter.averageRatio(
                    control?.reviewBatchesPerPr,
                    annotation: control.map { "\($0.reviewBatches) total" },
                    unknownReason: noData
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.reviewBatchesPerPr) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-ci-fix-loops",
                metric: "CI-fix loops per family",
                treatment: TokenUsageFormatter.ciFixLoops(
                    mean: treatment?.ciFixLoopsPerFamily,
                    median: treatment?.medianCiFixLoopsPerFamily,
                    unknownReason: noData
                ),
                control: TokenUsageFormatter.ciFixLoops(
                    mean: control?.ciFixLoopsPerFamily,
                    median: control?.medianCiFixLoopsPerFamily,
                    unknownReason: noData
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.ciFixLoopsPerFamily) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-first-ci",
                metric: "First-attempt CI pass rate",
                treatment: TokenUsageFormatter.ratePercent(
                    treatment?.firstAttemptCiPassRate,
                    numerator: treatment?.firstAttemptCiPasses,
                    denominator: treatment?.ciObservedFamilies,
                    unknownReason: noCi
                ),
                control: TokenUsageFormatter.ratePercent(
                    control?.firstAttemptCiPassRate,
                    numerator: control?.firstAttemptCiPasses,
                    denominator: control?.ciObservedFamilies,
                    unknownReason: noCi
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedPercentagePointDelta(deltas?.firstAttemptCiPassRate) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-time-to-merge",
                metric: "Median time to merge",
                detail: "First launch to merge over merged families",
                treatment: TokenUsageFormatter.durationSeconds(
                    treatment?.medianTimeToMergeSecs,
                    unknownReason: noMerged
                ),
                control: TokenUsageFormatter.durationSeconds(
                    control?.medianTimeToMergeSecs,
                    unknownReason: noMerged
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedDurationSecondsDelta(deltas?.medianTimeToMergeSecs) : nil
            ),
            ExperimentComparisonRow(
                id: "outcome-post-merge-followups",
                metric: "Post-merge follow-ups / merged PR",
                treatment: TokenUsageFormatter.averageRatio(
                    treatment?.postMergeFollowupsPerMergedPr,
                    annotation: treatment.map { "\($0.postMergeFollowups) total" },
                    unknownReason: noMerged
                ),
                control: TokenUsageFormatter.averageRatio(
                    control?.postMergeFollowupsPerMergedPr,
                    annotation: control.map { "\($0.postMergeFollowups) total" },
                    unknownReason: noMerged
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.postMergeFollowupsPerMergedPr) : nil
            ),
        ]
    }

    private static func buildDriverBreakdowns(
        treatment: [DriverOutcomes],
        control: [DriverOutcomes]
    ) -> [ExperimentDriverComparison] {
        let treatmentByDriver = Dictionary(uniqueKeysWithValues: treatment.map { ($0.driver, $0.outcomes) })
        let controlByDriver = Dictionary(uniqueKeysWithValues: control.map { ($0.driver, $0.outcomes) })
        let drivers = Set(treatmentByDriver.keys).union(controlByDriver.keys).sorted()
        return drivers.map { driver in
            let t = treatmentByDriver[driver]
            let c = controlByDriver[driver]
            return ExperimentDriverComparison(
                driver: driver,
                label: TokenUsageFormatter.experimentDriverLabel(driver),
                treatmentFamilies: t?.families ?? 0,
                controlFamilies: c?.families ?? 0,
                rows: buildOutcomeRows(treatment: t, control: c, deltas: nil)
            )
        }
    }
}
