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
    var description: String = ""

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
    var notApplicable: UInt64 = 0
    var notRecorded: UInt64
    var mixed: UInt64
}

struct ExperimentComparisonRow: Identifiable, Equatable, Sendable {
    var id: String
    var metric: String
    var detail: String?
    var detailEpochS: Int64? = nil
    var treatment: TokenUsageFormatter.Figure
    var control: TokenUsageFormatter.Figure
    var delta: TokenUsageFormatter.Figure?
    var treatmentDrillDownArm: String?
    var controlDrillDownArm: String?
    /// Present on PR-family outcome rows. Usage rows leave this `nil`.
    var betterWhen: OutcomeMetricBetterWhen? = nil

    var displayedDeltaTone: OutcomeDeltaTone {
        betterWhen?.tone(displayedDelta: delta) ?? .neutral
    }
}

struct ExperimentDriverComparison: Identifiable, Equatable, Sendable {
    var driver: String
    var label: String
    var treatmentFamilies: UInt64
    var controlFamilies: UInt64
    var showDeltaColumn: Bool = false
    var notComparableReason: String? = nil
    var estimatedUsdNotComparableReason: String? = nil
    var affectedStageRunTitle: String = "Affected stage per-run figures"
    var affectedStageRunSubtitle: String? = nil
    var affectedStageRunCostNotComparableReason: String? = nil
    var affectedStageRunRows: [ExperimentComparisonRow] = []
    var rows: [ExperimentComparisonRow]

    var id: String { driver }
}

/// Why the Experiments duration card has, or does not have, an engine
/// duration object. Loading and failed replies are distinct from an older
/// engine that answered successfully without the object.
enum ExperimentDurationAvailability: Equatable, Sendable {
    case reported(ExperimentExecutionOutcomes)
    case loading
    case failed(String)
    case olderEngine
    /// No matching outcomes reply has arrived yet and no request is in flight.
    case pending

    var outcomes: ExperimentExecutionOutcomes? {
        if case .reported(let outcomes) = self { return outcomes }
        return nil
    }
}

struct ExperimentComparisonSnapshot: Equatable, Sendable {
    var experimentDescription: String? = nil
    var timing: ExperimentTiming? = nil
    var readout: ExperimentReadout? = nil
    var wholeFamilyReadout: ExperimentReadout? = nil
    var health: ExperimentHealth? = nil
    var applicableDrivers: [String] = []
    var target: ExperimentComparisonTarget
    var title: String
    var treatmentColumnTitle: String
    var controlColumnTitle: String
    var stateLabel: String
    var stateTone: ExperimentStateTone
    var masterSwitchOff: Bool
    var primaryStage: String? = nil
    var runPredicateLabel: String? = nil
    var reachedStage: Bool = false
    var treatmentFamilies: UInt64?
    var treatmentEnrolledFamilies: UInt64? = nil
    var treatmentQualifyingFamilies: UInt64? = nil
    var controlFamilies: UInt64?
    var controlEnrolledFamilies: UInt64? = nil
    var controlQualifyingFamilies: UInt64? = nil
    var excluded: ExperimentExcludedCounts?
    var excludedNotApplicableReason: String? = nil
    var usageSubtitle: String
    var usageRows: [ExperimentComparisonRow]
    var usageWarnings: [String]
    var captureStartEpochS: Int64? = nil
    var affectedStageRunTitle: String = "Affected stage per-run figures"
    var affectedStageRunSubtitle: String? = nil
    var affectedStageRunCostNotComparableReason: String? = nil
    var affectedStageRunRows: [ExperimentComparisonRow] = []
    var outcomeSubtitle: String
    var outcomeRows: [ExperimentComparisonRow]
    var quotaShareSubtitle: String? = nil
    var quotaShareRows: [ExperimentComparisonRow] = []
    var comparable: Bool
    var showDeltaColumn: Bool
    var notComparableReason: String?
    var pricingTableAsOf: String? = nil
    var estimatedUsdNotComparableReason: String? = nil
    var supportsDriverSplit: Bool
    var availableDrivers: [String] = []
    var selectedDriverFilter: String? = nil
    var driverBreakdowns: [ExperimentDriverComparison]
    var supportsOverTimeTrend: Bool
    var notes: [String]
    func displayNote(_ note: String, now: Date = Date(), calendar: Calendar = .current) -> String {
        FriendlyDateProse(note, now: now, calendar: calendar).text
    }
    /// Engine-computed actual-driver duration and guardrail cohort.
    var executionDurationsState: ExperimentDurationAvailability = .pending
    var executionDurations: ExperimentExecutionOutcomes? {
        executionDurationsState.outcomes
    }
}

/// Pure navigation state transitions from the Experiments tab to Breakdown and
/// Over time, separated from SwiftUI view state so they can be unit tested.
struct ExperimentDrillDownState: Equatable, Sendable {
    var tab: TokenUsageTab
    var selectedExperiment: String
    var groupPrimary: UsageDimension?
    var groupSecondary: UsageDimension?
    var selectedFilterValues: [UsageDimension: Set<String>]
    var range: TokenUsageRangePreset
}

enum ExperimentNavigation {
    static func comparisonTarget(afterSelecting experiment: String?, current: ExperimentComparisonTarget?) -> ExperimentComparisonTarget? {
        current == .sol ? .sol : experiment.map(ExperimentComparisonTarget.experiment)
    }

    /// Clicking a usage cell opens Breakdown filtered to that arm with the
    /// experiment selected. Whole experiment carries all history into the
    /// destination; Window range keeps the range already on the window.
    static func drillDownToBreakdown(
        experiment: String,
        arm: String,
        period: ExperimentPeriod,
        currentRange: TokenUsageRangePreset
    ) -> ExperimentDrillDownState {
        ExperimentDrillDownState(
            tab: .breakdown,
            selectedExperiment: experiment,
            groupPrimary: nil,
            groupSecondary: nil,
            selectedFilterValues: [.experimentArm: [arm]],
            range: period.destinationRange(current: currentRange)
        )
    }

    /// Jumping to Over time groups by `experiment_arm` for the selected
    /// experiment, clearing any single-arm filter so both arms plot together.
    static func jumpToOverTime(
        experiment: String,
        existingFilters: [UsageDimension: Set<String>],
        period: ExperimentPeriod,
        currentRange: TokenUsageRangePreset
    ) -> ExperimentDrillDownState {
        ExperimentDrillDownState(
            tab: .overTime,
            selectedExperiment: experiment,
            groupPrimary: .experimentArm,
            groupSecondary: nil,
            selectedFilterValues: TokenUsageTree.filtersAfterExperimentChange(existingFilters),
            range: period.destinationRange(current: currentRange)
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

    /// List-price estimate per merged family (or per affected-stage run).
    /// Unpriced counts are preserved both when an estimate is present and when
    /// all runs are unpriced, never shown as `$0.00`.
    static func estimatedUsdPerFamily(
        _ value: Double?,
        unpricedRuns: UInt64 = 0,
        unpricedMerged: UInt64 = 0,
        includeMergedUnpriced: Bool = true,
        unknownReason: String = "unknown"
    ) -> Figure {
        let unpricedNote: String? = if unpricedRuns > 0 || (includeMergedUnpriced && unpricedMerged > 0) {
            if includeMergedUnpriced {
                "\(unpricedRuns) unpriced runs, \(unpricedMerged) merged unpriced"
            } else {
                "\(unpricedRuns) unpriced runs"
            }
        } else {
            nil
        }
        guard let value else {
            if let unpricedNote {
                return .unknown("unpriced (\(unpricedNote))")
            }
            return .unknown(unknownReason)
        }
        var figure = Figure.known(usdAmount(value))
        figure.annotation = unpricedNote
        return figure
    }

    /// Signed estimated-USD delta (`+est. $1.23`, `-est. $0.40`, `est. $0.00`).
    static func signedUsdDelta(_ value: Double?) -> Figure {
        guard let value else { return .unknown("unknown") }
        if abs(value) < 0.005 {
            return .known(usdAmount(0))
        }
        let sign = value > 0 ? "+" : "-"
        return .known("\(sign)\(usdAmount(abs(value)))")
    }

    /// Model-group scope note for a non-all-models allowance. Its fitted
    /// weights are an average over the driver's model mix.
    fileprivate static func quotaModelScopeNote(coversAllModels: Bool, modelGroup: String?) -> String? {
        guard !coversAllModels, let modelGroup, !modelGroup.isEmpty else { return nil }
        return "model group: \(modelGroup); weights average over the driver's model mix"
    }

    /// Estimated percentage points of a weekly quota per merged family.
    static func quotaShareFigure(_ line: QuotaShareLine?) -> Figure {
        guard let line else { return .unknown("no runs") }
        if let percent = line.percentPerMergedFamily {
            let se = line.standardError.map { " ± \(quotaPoints($0))" } ?? ""
            return .known("\(quotaPoints(percent))%\(se)")
        }
        if let reason = line.notCalibratedReason, !reason.isEmpty {
            return .unknown("not calibrated (\(reason))")
        }
        return .unknown("not calibrated")
    }

    static func quotaShareDeltaFigure(_ delta: QuotaShareDelta?) -> Figure? {
        guard let delta else { return nil }
        let scope = quotaModelScopeNote(coversAllModels: delta.coversAllModels, modelGroup: delta.modelGroup)
        if let percent = delta.percentPerMergedFamily {
            let se = delta.standardError.map { " ± \(quotaPoints($0))" } ?? ""
            return .known("\(signedQuotaPoints(percent))%\(se)", annotation: scope)
        }
        if let reason = delta.notCalibratedReason, !reason.isEmpty {
            let base = "not calibrated (\(reason))"
            return .unknown(scope.map { "\(base); \($0)" } ?? base)
        }
        return .unknown(scope.map { "not calibrated; \($0)" } ?? "not calibrated")
    }

    static func kiroQuotaShareFigure(_ share: KiroQuotaShare?) -> Figure {
        guard let share else { return .unknown("no Kiro runs") }
        if let percent = share.percentPerMergedFamily {
            var figure = Figure.known("\(quotaPoints(percent))%")
            if share.lowerBound {
                figure.annotation = "lower bound"
            }
            return figure
        }
        return .unknown("allowance not set")
    }

    static func kiroQuotaShareDeltaFigure(_ delta: KiroQuotaShareDelta?) -> Figure? {
        guard let delta else { return nil }
        if let percent = delta.percentPerMergedFamily {
            return Figure.known("\(signedQuotaPoints(percent))%")
        }
        return .unknown(delta.notComparableReason ?? "allowance not set")
    }

    fileprivate static func quotaPoints(_ value: Double) -> String {
        guard value.isFinite else { return "unknown" }
        if value == 0 { return "0" }
        let decimals = min(max(2.0 - floor(log10(abs(value))), 0.0), 9.0)
        return String(format: "%.\(Int(decimals))f", value)
    }

    fileprivate static func signedQuotaPoints(_ value: Double) -> String {
        guard value.isFinite else { return "unknown" }
        if value == 0 { return "0" }
        let body = quotaPoints(abs(value))
        return value > 0 ? "+\(body)" : "-\(body)"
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
        case "finished":
            // A closed experiment holds no lane.
            return ("finished", .inactive)
        default:
            parts.append(entry.state)
            tone = .inactive
        }
        if let lane = entry.lane, !lane.isEmpty {
            parts.append("lane \(lane)")
        } else {
            parts.append("no lane")
        }
        if !entry.applicableDrivers.isEmpty {
            parts.append("drivers: \(entry.applicableDrivers.joined(separator: ", "))")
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
    /// Picker options for the Experiments tab: live registered experiments
    /// (`split`/`all`) first in engine registration order, followed by non-live
    /// registered entries (`off`/`held`/`waiting`) in registration order,
    /// followed by finished experiments, then any other observed keys, followed
    /// by the Sol/Astra adapter. Finished experiments are listed whether or not
    /// the window's range observed them.
    static func pickerOptions(
        registered: [ExperimentListEntry]?,
        finished: [ExperimentListEntry] = [],
        observed: [UsageObservedExperiment]
    ) -> [ExperimentPickerOption] {
        // Absence is an unavailable registry, not proof that every key is retired.
        guard let registered else { return [] }
        let live = registered.filter { $0.state == "split" || $0.state == "all" }
        let inactive = registered.filter { $0.state != "split" && $0.state != "all" }
        var options: [ExperimentPickerOption] = []
        var seen = Set<String>()
        for entry in live + inactive + finished {
            seen.insert(entry.key)
            options.append(ExperimentPickerOption(
                target: .experiment(entry.key),
                label: "\(entry.key) (\(pickerStateLabel(entry)))",
                description: entry.description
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

    private static func pickerStateLabel(_ entry: ExperimentListEntry) -> String {
        switch entry.state {
        case "held": return "held by \(entry.heldBy ?? "another experiment")"
        case "waiting":
            let waiting = entry.waitingOn.isEmpty ? "required flags" : entry.waitingOn.joined(separator: ", ")
            return "waiting on \(waiting)"
        default: return entry.state
        }
    }

    /// Build a comparison view model for a registered or historical experiment
    /// from the engine's arm-grouped `TokenUsageRowsReport` and
    /// `ExperimentOutcomesReport`. Every figure, including overall and
    /// per-driver deltas, comes from the engine. Never computes ratios or deltas
    /// in Swift.
    static func buildExperiment(
        key: String,
        usageReport: TokenUsageRowsReport?,
        outcomesReport: ExperimentOutcomesReport?,
        registryEntries: [ExperimentListEntry]? = nil,
        masterSwitchOn: Bool? = nil,
        estimateUsd: Bool,
        driverFilter: String? = nil,
        outcomesLoading: Bool = false,
        outcomesError: String? = nil,
        isAllTime: Bool = false
    ) -> ExperimentComparisonSnapshot {
        let entries = outcomesReport.map { $0.experiments + ($0.finishedExperiments ?? []) } ?? registryEntries
        let entry = entries?.first(where: { $0.key == key })
        let resolvedMasterSwitchOn = outcomesReport?.masterSwitchOn ?? masterSwitchOn ?? true
        let hasRegistry = outcomesReport != nil || registryEntries != nil
        let (stateLabel, stateTone) = TokenUsageFormatter.experimentStateDescription(
            entry,
            masterSwitchOn: resolvedMasterSwitchOn
        )

        let outcomes = outcomesReport?.outcomes
        let matchedOutcomes = outcomes?.experiment == key ? outcomes : nil
        let treatmentOutcomeArm = matchedOutcomes?.arms.first(where: { $0.arm == "treatment" })
        let controlOutcomeArm = matchedOutcomes?.arms.first(where: { $0.arm == "control" })
        let applicableDrivers = matchedOutcomes?.applicableDrivers ?? entry?.applicableDrivers ?? []
        let primaryStage = matchedOutcomes?.primaryStage ?? entry?.primaryStage
        let runPredicateLabel = matchedOutcomes?.runPredicateLabel ?? entry?.runPredicateLabel
        let reachedStage = matchedOutcomes?.reachedStage ?? false

        let availableDrivers = Array(
            Set(applicableDrivers)
                .union((treatmentOutcomeArm?.byDriver ?? []).map(\.driver))
                .union((controlOutcomeArm?.byDriver ?? []).map(\.driver))
        ).sorted()
        let activeDriver = driverFilter.flatMap { availableDrivers.contains($0) ? $0 : nil }

        let treatmentMetrics: FamilyOutcomeMetrics?
        let controlMetrics: FamilyOutcomeMetrics?
        let comparable: Bool
        let deltas: ExperimentOutcomeDeltas?
        let notComparableReason: String?
        let estimatedUsdNotComparableReason: String?
        if let activeDriver {
            let emptyCohort = FamilyOutcomeMetrics(
                families: 0,
                enrolledFamilies: primaryStage != nil ? 0 : nil,
                qualifyingFamilies: primaryStage != nil ? 0 : nil,
                affectedStageRuns: primaryStage.map {
                    AffectedStageRunStats(stage: $0)
                }
            )
            treatmentMetrics = treatmentOutcomeArm.map { arm in
                arm.byDriver.first(where: { $0.driver == activeDriver })?.outcomes ?? emptyCohort
            }
            controlMetrics = controlOutcomeArm.map { arm in
                arm.byDriver.first(where: { $0.driver == activeDriver })?.outcomes ?? emptyCohort
            }
            let driverComparison = matchedOutcomes?.byDriver.first(where: { $0.driver == activeDriver })
            comparable = driverComparison?.comparable ?? false
            deltas = comparable ? driverComparison?.deltas : nil
            if matchedOutcomes != nil, !comparable {
                notComparableReason = driverComparison?.notComparableReason
                    ?? "Sample size threshold not reached."
            } else {
                notComparableReason = nil
            }
            estimatedUsdNotComparableReason = comparable
                ? driverComparison?.estimatedUsdNotComparableReason
                : nil
        } else {
            treatmentMetrics = treatmentOutcomeArm?.outcomes
            controlMetrics = controlOutcomeArm?.outcomes
            comparable = matchedOutcomes?.comparable ?? false
            deltas = comparable ? matchedOutcomes?.deltas : nil
            if matchedOutcomes != nil, !comparable {
                notComparableReason = matchedOutcomes?.notComparableReason
                    ?? "Sample size threshold not reached."
            } else {
                notComparableReason = nil
            }
            estimatedUsdNotComparableReason = comparable
                ? matchedOutcomes?.estimatedUsdNotComparableReason
                : nil
        }

        let usage = buildUsageRows(
            key: key,
            usageReport: usageReport,
            estimateUsd: estimateUsd
        )

        let affectedStageRuns = buildAffectedStageRunSection(
            treatment: treatmentMetrics?.affectedStageRuns,
            control: controlMetrics?.affectedStageRuns,
            deltas: deltas?.affectedStageRuns,
            hasDeltas: deltas != nil,
            hasRunPredicate: runPredicateLabel != nil
        )

        let outcomeReasons: OutcomeUnknownReasons = if matchedOutcomes != nil {
            .experiment
        } else if outcomesLoading {
            OutcomeUnknownReasons(noFamilies: "loading", noMerged: "loading", noCi: "loading")
        } else {
            OutcomeUnknownReasons(noFamilies: "unavailable", noMerged: "unavailable", noCi: "unavailable")
        }
        let outcomeRows = buildOutcomeRows(
            treatment: treatmentMetrics,
            control: controlMetrics,
            deltas: deltas,
            primaryStage: primaryStage,
            reasons: outcomeReasons
        )

        let driverBreakdowns = buildDriverBreakdowns(
            treatment: treatmentOutcomeArm?.byDriver ?? [],
            control: controlOutcomeArm?.byDriver ?? [],
            comparisons: matchedOutcomes?.byDriver ?? [],
            primaryStage: primaryStage,
            hasRunPredicate: runPredicateLabel != nil
        )

        let excluded: ExperimentExcludedCounts? = matchedOutcomes.map {
            ExperimentExcludedCounts(
                stopped: $0.stoppedFamilies,
                notEnrolled: $0.notEnrolledFamilies,
                notApplicable: $0.notApplicableFamilies,
                notRecorded: $0.notRecordedFamilies,
                mixed: $0.mixedFamilies
            )
        }

        var scopeNotes: [String] = []
        if reachedStage, let primaryStage {
            scopeNotes.append("cohort: families that reached \(primaryStage)")
        }
        if let activeDriver {
            scopeNotes.append("first driver: \(TokenUsageFormatter.experimentDriverLabel(activeDriver))")
        } else if !applicableDrivers.isEmpty {
            scopeNotes.append("applicable drivers: \(applicableDrivers.joined(separator: ", "))")
        }
        let period = isAllTime ? "over all recorded time" : "over the selected time range"
        let outcomeSubtitle = if scopeNotes.isEmpty {
            "Per-family outcomes from first launch to merge \(period)."
        } else {
            "Per-family outcomes from first launch to merge \(period) (\(scopeNotes.joined(separator: " · ")))."
        }
        let usageScope = isAllTime ? "All recorded usage" : "Window-scoped usage"

        let executionDurationsState: ExperimentDurationAvailability
        if let durations = matchedOutcomes?.executionDurations {
            executionDurationsState = .reported(durations)
        } else if outcomesLoading {
            executionDurationsState = .loading
        } else if let outcomesError, !outcomesError.isEmpty {
            executionDurationsState = .failed(outcomesError)
        } else if matchedOutcomes != nil {
            executionDurationsState = .olderEngine
        } else {
            executionDurationsState = .pending
        }

        return ExperimentComparisonSnapshot(
            experimentDescription: matchedOutcomes?.experimentDescription ?? entry?.description,
            timing: matchedOutcomes?.timing,
            readout: matchedOutcomes?.readout,
            wholeFamilyReadout: matchedOutcomes?.wholeFamilyReadout,
            health: matchedOutcomes?.health,
            applicableDrivers: matchedOutcomes?.applicableDrivers ?? [],
            target: .experiment(key),
            title: key,
            treatmentColumnTitle: "Treatment",
            controlColumnTitle: "Control",
            stateLabel: stateLabel,
            stateTone: stateTone,
            masterSwitchOff: hasRegistry && !resolvedMasterSwitchOn,
            primaryStage: primaryStage,
            runPredicateLabel: runPredicateLabel,
            reachedStage: reachedStage,
            treatmentFamilies: treatmentMetrics?.families,
            treatmentEnrolledFamilies: treatmentMetrics?.enrolledFamilies,
            treatmentQualifyingFamilies: treatmentMetrics?.qualifyingFamilies,
            controlFamilies: controlMetrics?.families,
            controlEnrolledFamilies: controlMetrics?.enrolledFamilies,
            controlQualifyingFamilies: controlMetrics?.qualifyingFamilies,
            excluded: excluded,
            excludedNotApplicableReason: nil,
            usageSubtitle: activeDriver.map {
                "\(usageScope) grouped by experiment arm for \(TokenUsageFormatter.experimentDriverLabel($0)). Click a Treatment or Control cell to inspect those runs in Breakdown."
            } ?? "\(usageScope) grouped by experiment arm. Click a Treatment or Control cell to inspect those runs in Breakdown.",
            usageRows: usage.rows,
            usageWarnings: usage.warnings,
            captureStartEpochS: usageReport?.spansCaptureBoundary == true ? usageReport?.captureStartEpochS : nil,
            affectedStageRunTitle: affectedStageRuns.title,
            affectedStageRunSubtitle: affectedStageRuns.subtitle,
            affectedStageRunCostNotComparableReason: affectedStageRuns.costNotComparableReason,
            affectedStageRunRows: affectedStageRuns.rows,
            outcomeSubtitle: outcomeSubtitle,
            outcomeRows: outcomeRows,
            quotaShareSubtitle: activeDriver == nil ? Self.quotaShareSubtitle : nil,
            quotaShareRows: activeDriver == nil
                ? buildQuotaShareRows(
                    treatment: treatmentOutcomeArm,
                    control: controlOutcomeArm,
                    deltas: matchedOutcomes?.quotaShareDeltas ?? [],
                    kiroDelta: matchedOutcomes?.kiroQuotaShareDelta
                )
                : [],
            comparable: comparable,
            showDeltaColumn: deltas != nil,
            notComparableReason: notComparableReason,
            pricingTableAsOf: matchedOutcomes?.pricingTableAsOf,
            estimatedUsdNotComparableReason: estimatedUsdNotComparableReason,
            supportsDriverSplit: activeDriver == nil,
            availableDrivers: availableDrivers,
            selectedDriverFilter: activeDriver,
            driverBreakdowns: driverBreakdowns,
            supportsOverTimeTrend: true,
            notes: matchedOutcomes?.notes ?? [],
            executionDurationsState: executionDurationsState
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
                detail: "All recorded runs of merged PR families",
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
                id: FamilyOutcomeMetric.tokensPerFinishedFamily.rowId,
                metric: FamilyOutcomeMetric.tokensPerFinishedFamily.title,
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
                ),
                betterWhen: FamilyOutcomeMetric.tokensPerFinishedFamily.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.mergeRate.rowId,
                metric: FamilyOutcomeMetric.mergeRate.title,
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
                ),
                betterWhen: FamilyOutcomeMetric.mergeRate.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.revisionsPerFamily.rowId,
                metric: FamilyOutcomeMetric.revisionsPerFamily.title,
                treatment: TokenUsageFormatter.averageRatio(sol?.outcomes?.revisionsPerFamily),
                control: TokenUsageFormatter.averageRatio(astra?.outcomes?.revisionsPerFamily),
                betterWhen: FamilyOutcomeMetric.revisionsPerFamily.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.revisionsPerMergedPr.rowId,
                metric: FamilyOutcomeMetric.revisionsPerMergedPr.title,
                treatment: TokenUsageFormatter.averageRatio(
                    sol?.revisionsPerMergedPr,
                    annotation: sol.map { "\($0.revisionsBeforeMerge) rev" },
                    unknownReason: "no merged PRs"
                ),
                control: TokenUsageFormatter.averageRatio(
                    astra?.revisionsPerMergedPr,
                    annotation: astra.map { "\($0.revisionsBeforeMerge) rev" },
                    unknownReason: "no merged PRs"
                ),
                betterWhen: FamilyOutcomeMetric.revisionsPerMergedPr.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.reviewFindingsPerPr.rowId,
                metric: FamilyOutcomeMetric.reviewFindingsPerPr.title,
                treatment: TokenUsageFormatter.averageRatio(
                    sol?.findingsPerPr,
                    annotation: sol.map { "\($0.reviewFindings) total" },
                    unknownReason: "no PRs"
                ),
                control: TokenUsageFormatter.averageRatio(
                    astra?.findingsPerPr,
                    annotation: astra.map { "\($0.reviewFindings) total" },
                    unknownReason: "no PRs"
                ),
                betterWhen: FamilyOutcomeMetric.reviewFindingsPerPr.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.ciFixLoopsPerFamily.rowId,
                metric: FamilyOutcomeMetric.ciFixLoopsPerFamily.title,
                treatment: TokenUsageFormatter.ciFixLoops(mean: sol?.outcomes?.ciFixLoopsPerFamily, median: sol?.outcomes?.medianCiFixLoopsPerFamily),
                control: TokenUsageFormatter.ciFixLoops(mean: astra?.outcomes?.ciFixLoopsPerFamily, median: astra?.outcomes?.medianCiFixLoopsPerFamily),
                betterWhen: FamilyOutcomeMetric.ciFixLoopsPerFamily.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.firstAttemptCiPassRate.rowId,
                metric: FamilyOutcomeMetric.firstAttemptCiPassRate.title,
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
                ),
                betterWhen: FamilyOutcomeMetric.firstAttemptCiPassRate.betterWhen
            ),
            ExperimentComparisonRow(
                id: FamilyOutcomeMetric.medianTimeToMerge.rowId,
                metric: FamilyOutcomeMetric.medianTimeToMerge.title,
                treatment: TokenUsageFormatter.durationSeconds(sol?.outcomes?.medianTimeToMergeSecs),
                control: TokenUsageFormatter.durationSeconds(astra?.outcomes?.medianTimeToMergeSecs),
                betterWhen: FamilyOutcomeMetric.medianTimeToMerge.betterWhen
            ),
        ]

        let usageWarnings = [
            "Sol vs Astra follows the original eligible family assignment, including retries in the other model. Usage covers enrolled runs; token totals cover merged families. Breakdown and Over time group registered experiments."
        ]
        let driverBreakdowns = buildDriverBreakdowns(
            treatment: sol?.byDriver ?? [],
            control: astra?.byDriver ?? [],
            comparisons: []
        )
        let usageSubtitle = isAllTime
            ? "Merged PR family runs and tokens across all time from the Sol ledger."
            : "Merged PR family runs and tokens for families whose first launch is in the selected range."
        let outcomeSubtitle = isAllTime
            ? "All-time PR outcomes from the Sol comparison ledger."
            : "PR outcomes for families whose first launch is in the selected range."
        let excludedReason = report.excludedNotApplicableReason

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
            let tUsd = groupUsdFigure(group: treatmentGroup)
            let cUsd = groupUsdFigure(group: controlGroup)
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
            let floorDate = TokenUsageFormatter.localDateString(epochS: usageReport.captureStartEpochS)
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
        if let creditNote = usageReport.coverage.notes.first(where: { $0.code == "credit_billed_excluded" }) {
            warnings.append(creditNote.detail)
        } else if usageReport.coverage.runsExcludedCreditBilled > 0 {
            let count = usageReport.coverage.runsExcludedCreditBilled
            warnings.append(
                "\(count) credit-billed run\(count == 1 ? "" : "s") are left out of token totals and token coverage (reported separately in credits, never counted as zero tokens)"
            )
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
        group: UsageGroup?
    ) -> TokenUsageFormatter.Figure {
        guard let group else {
            return .unknown("no runs")
        }
        return TokenUsageFormatter.usd(measurement: group.measurement) ?? .unknown("unpriceable")
    }

    // MARK: - Affected stage per-run section

    private static func buildAffectedStageRunSection(
        treatment: AffectedStageRunStats?,
        control: AffectedStageRunStats?,
        deltas: AffectedStageRunDeltas?,
        hasDeltas: Bool,
        hasRunPredicate: Bool = false
    ) -> (title: String, subtitle: String?, costNotComparableReason: String?, rows: [ExperimentComparisonRow]) {
        guard let stage = treatment?.stage ?? control?.stage else {
            return ("Affected stage per-run figures", nil, nil, [])
        }
        let predicate = treatment?.predicateLabel ?? control?.predicateLabel
        let stageWideWithPredicate = predicate == nil && hasRunPredicate
        let title = stageWideWithPredicate ? "Primary stage per-run figures" : "Affected stage per-run figures"
        let subtitle = if let predicate {
            "Per-run figures for \(stage) — \(predicate) (open and merged qualifying families)."
        } else if stageWideWithPredicate {
            "Per-run figures for all runs in stage \(stage) across families that reached it (open and merged; includes runs outside the launch predicate)."
        } else {
            "Per-run figures for stage \(stage) across qualifying families (open and merged)."
        }
        func runCountFigure(_ stats: AffectedStageRunStats?) -> TokenUsageFormatter.Figure {
            guard let stats else { return .unknown("no data") }
            let annotation = stats.runsUnmeasured > 0 ? "(\(stats.runsMeasured)/\(stats.runs) measured)" : nil
            return .known(TokenUsageFormatter.grouped(Int64(stats.runs)), annotation: annotation)
        }
        func tokensPerRunFigure(_ value: Double?, stats: AffectedStageRunStats?) -> TokenUsageFormatter.Figure {
            if let stats, stats.runs == 0 {
                return .unknown("no runs")
            }
            return TokenUsageFormatter.tokensPerFamily(
                value,
                unmeasuredMerged: stats?.runsUnmeasured ?? 0,
                unknownReason: "no measured runs"
            )
        }
        func usdPerRunFigure(_ value: Double?, stats: AffectedStageRunStats?) -> TokenUsageFormatter.Figure {
            if let stats, stats.runs == 0 {
                return .unknown("no runs")
            }
            return TokenUsageFormatter.estimatedUsdPerFamily(
                value,
                unpricedRuns: stats?.runsUnpriced ?? 0,
                unpricedMerged: 0,
                includeMergedUnpriced: false,
                unknownReason: "no priced runs"
            )
        }
        let rows: [ExperimentComparisonRow] = [
            ExperimentComparisonRow(
                id: "stage-runs-count",
                metric: stageWideWithPredicate ? "Primary-stage runs (\(stage))" : "Affected runs (\(stage))",
                detail: predicate,
                treatment: runCountFigure(treatment),
                control: runCountFigure(control),
                delta: hasDeltas ? .unknown("—") : nil
            ),
            ExperimentComparisonRow(
                id: "stage-runs-mean-usd",
                metric: stageWideWithPredicate ? "Mean estimated cost per \(stage) run" : "Mean estimated cost per affected run",
                detail: "API-equivalent list price over priced runs in \(stage); not billing",
                treatment: usdPerRunFigure(treatment?.meanEstimatedUsdPerRun, stats: treatment),
                control: usdPerRunFigure(control?.meanEstimatedUsdPerRun, stats: control),
                delta: hasDeltas ? TokenUsageFormatter.signedUsdDelta(deltas?.meanEstimatedUsdPerRun) : nil,
                betterWhen: .lower
            ),
            ExperimentComparisonRow(
                id: "stage-runs-median-usd",
                metric: stageWideWithPredicate ? "Median estimated cost per \(stage) run" : "Median estimated cost per affected run",
                detail: "Over priced runs in \(stage)",
                treatment: usdPerRunFigure(treatment?.medianEstimatedUsdPerRun, stats: treatment),
                control: usdPerRunFigure(control?.medianEstimatedUsdPerRun, stats: control),
                delta: hasDeltas ? TokenUsageFormatter.signedUsdDelta(deltas?.medianEstimatedUsdPerRun) : nil,
                betterWhen: .lower
            ),
            ExperimentComparisonRow(
                id: "stage-runs-mean-tokens",
                metric: stageWideWithPredicate ? "Mean tokens per \(stage) run" : "Mean tokens per affected run",
                detail: "Over measured runs in \(stage)",
                treatment: tokensPerRunFigure(treatment?.meanTokensPerRun, stats: treatment),
                control: tokensPerRunFigure(control?.meanTokensPerRun, stats: control),
                delta: hasDeltas ? TokenUsageFormatter.signedTokenDelta(deltas?.meanTokensPerRun) : nil,
                betterWhen: .lower
            ),
            ExperimentComparisonRow(
                id: "stage-runs-median-tokens",
                metric: stageWideWithPredicate ? "Median tokens per \(stage) run" : "Median tokens per affected run",
                detail: "Over measured runs in \(stage)",
                treatment: tokensPerRunFigure(treatment?.medianTokensPerRun, stats: treatment),
                control: tokensPerRunFigure(control?.medianTokensPerRun, stats: control),
                delta: hasDeltas ? TokenUsageFormatter.signedTokenDelta(deltas?.medianTokensPerRun) : nil,
                betterWhen: .lower
            ),
            ExperimentComparisonRow(
                id: "stage-runs-per-qualifying-family",
                metric: stageWideWithPredicate ? "Runs per family reaching \(stage)" : "Affected runs per qualifying family",
                detail: stageWideWithPredicate ? "Mean runs in \(stage) per family that reached it" : "Mean matching runs per qualifying family",
                treatment: TokenUsageFormatter.averageRatio(
                    treatment?.runsPerQualifyingFamily,
                    unknownReason: "no qualifying families"
                ),
                control: TokenUsageFormatter.averageRatio(
                    control?.runsPerQualifyingFamily,
                    unknownReason: "no qualifying families"
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedAverageDelta(deltas?.runsPerQualifyingFamily) : nil,
                betterWhen: .lower
            ),
        ]
        return (title, subtitle, hasDeltas ? deltas?.estimatedUsdNotComparableReason : nil, rows)
    }

    // MARK: - Outcome section

    private static func buildOutcomeRows(
        treatment: FamilyOutcomeMetrics?,
        control: FamilyOutcomeMetrics?,
        deltas: ExperimentOutcomeDeltas?,
        primaryStage: String? = nil,
        reasons: OutcomeUnknownReasons = .experiment
    ) -> [ExperimentComparisonRow] {
        let hasDeltas = deltas != nil
        var seenStages = Set<String>()
        var orderedStages = ((treatment?.stageTokens ?? []) + (control?.stageTokens ?? [])
            + (deltas?.stageTokens ?? [])).map(\.stage).filter { seenStages.insert($0).inserted }
        if let primaryStage, seenStages.contains(primaryStage) {
            orderedStages.removeAll { $0 == primaryStage }
            orderedStages.insert(primaryStage, at: 0)
        }
        let stageRows = orderedStages.flatMap { stage -> [ExperimentComparisonRow] in
            let t = treatment?.stageTokens.first { $0.stage == stage }
            let c = control?.stageTokens.first { $0.stage == stage }
            let d = deltas?.stageTokens.first { $0.stage == stage }
            let stageCost = ExperimentComparisonRow(
                id: "outcome-stage-\(stage)-usd",
                metric: "\(stage) estimated cost per finished family",
                detail: stage == primaryStage
                    ? "Primary stage; API-equivalent list-price estimate over fully priced merged families"
                    : "API-equivalent list-price estimate over fully priced merged families",
                treatment: TokenUsageFormatter.estimatedUsdPerFamily(
                    t?.meanEstimatedUsdPerMergedFamily
                        ?? (treatment?.estimatedUsdPerMergedFamily != nil ? 0 : nil),
                    unpricedRuns: treatment?.unpricedRuns ?? 0,
                    unpricedMerged: treatment?.mergedFamiliesCostUnpriced ?? 0,
                    unknownReason: reasons.noMerged
                ),
                control: TokenUsageFormatter.estimatedUsdPerFamily(
                    c?.meanEstimatedUsdPerMergedFamily
                        ?? (control?.estimatedUsdPerMergedFamily != nil ? 0 : nil),
                    unpricedRuns: control?.unpricedRuns ?? 0,
                    unpricedMerged: control?.mergedFamiliesCostUnpriced ?? 0,
                    unknownReason: reasons.noMerged
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedUsdDelta(d?.meanEstimatedUsdPerMergedFamily) : nil,
                betterWhen: .lower
            )
            let stageTokens = ExperimentComparisonRow(
                id: "outcome-stage-\(stage)",
                metric: "\(stage) tokens per finished family",
                detail: stage == primaryStage
                    ? "Primary stage; mean over fully measured merged families"
                    : "Mean over fully measured merged families",
                treatment: TokenUsageFormatter.tokensPerFamily(
                    t?.meanTokensPerMergedFamily ?? (treatment?.tokensPerMergedFamily != nil ? 0 : nil),
                    unmeasuredMerged: treatment?.mergedFamiliesTokensUnmeasured ?? 0,
                    unknownReason: reasons.noMerged
                ),
                control: TokenUsageFormatter.tokensPerFamily(
                    c?.meanTokensPerMergedFamily ?? (control?.tokensPerMergedFamily != nil ? 0 : nil),
                    unmeasuredMerged: control?.mergedFamiliesTokensUnmeasured ?? 0,
                    unknownReason: reasons.noMerged
                ),
                delta: hasDeltas ? TokenUsageFormatter.signedTokenDelta(d?.meanTokensPerMergedFamily) : nil,
                betterWhen: .lower
            )
            return [stageCost, stageTokens]
        }
        let costMetrics: [FamilyOutcomeMetric] = [
            .estimatedUsdPerFinishedFamily,
            .medianEstimatedUsdPerFinishedFamily,
            .trimmedMeanEstimatedUsdPerFinishedFamily,
        ]
        let otherMetrics = FamilyOutcomeMetric.allCases.filter { !costMetrics.contains($0) }
        func makeRow(_ metric: FamilyOutcomeMetric) -> ExperimentComparisonRow {
            ExperimentComparisonRow(
                id: metric.rowId,
                metric: metric.title,
                detail: metric.detail,
                treatment: metric.figure(from: treatment, reasons: reasons),
                control: metric.figure(from: control, reasons: reasons),
                delta: hasDeltas ? metric.deltaFigure(from: deltas) : nil,
                betterWhen: metric.betterWhen
            )
        }
        return costMetrics.map(makeRow) + stageRows + otherMetrics.map(makeRow)
    }

    fileprivate static let quotaShareSubtitle =
        "Estimated share of each provider weekly allowance per merged family. Each allowance is its own pool; agy and agy-3p are not added. Fitted from the stored quota-weight calibration, not a provider reading."

    static func buildQuotaShareRows(
        treatment: ArmOutcomes?,
        control: ArmOutcomes?,
        deltas: [QuotaShareDelta],
        kiroDelta: KiroQuotaShareDelta?
    ) -> [ExperimentComparisonRow] {
        var keys: [(driver: String, limitId: String?)] = []
        var seen = Set<String>()
        func remember(driver: String, limitId: String?) {
            let id = quotaShareRowId(driver: driver, limitId: limitId)
            if seen.insert(id).inserted {
                keys.append((driver, limitId))
            }
        }
        for line in (treatment?.quotaShare ?? []) + (control?.quotaShare ?? []) {
            remember(driver: line.driver, limitId: line.limitId)
        }
        for delta in deltas {
            remember(driver: delta.driver, limitId: delta.limitId)
        }
        var idsByLabel: [String: Set<String>] = [:]
        func rememberLabel(driver: String, label: String?, limitId: String?) {
            guard let label, !label.isEmpty else { return }
            let key = quotaShareLabelKey(driver: driver, label: label)
            idsByLabel[key, default: []].insert(limitId ?? "")
        }
        for line in (treatment?.quotaShare ?? []) + (control?.quotaShare ?? []) {
            rememberLabel(driver: line.driver, label: line.limitLabel, limitId: line.limitId)
        }
        for delta in deltas {
            rememberLabel(driver: delta.driver, label: delta.limitLabel, limitId: delta.limitId)
        }
        let collidingLabels = Set(idsByLabel.filter { $0.value.count > 1 }.keys)
        let treatmentByKey = Dictionary(
            uniqueKeysWithValues: (treatment?.quotaShare ?? []).map {
                (quotaShareRowId(driver: $0.driver, limitId: $0.limitId), $0)
            }
        )
        let controlByKey = Dictionary(
            uniqueKeysWithValues: (control?.quotaShare ?? []).map {
                (quotaShareRowId(driver: $0.driver, limitId: $0.limitId), $0)
            }
        )
        let deltaByKey = Dictionary(
            uniqueKeysWithValues: deltas.map {
                (quotaShareRowId(driver: $0.driver, limitId: $0.limitId), $0)
            }
        )
        var rows = keys.map { key in
            let id = quotaShareRowId(driver: key.driver, limitId: key.limitId)
            let treatmentLine = treatmentByKey[id]
            let controlLine = controlByKey[id]
            let delta = deltaByKey[id]
            let sample = treatmentLine ?? controlLine
            let label = sample?.limitLabel ?? delta?.limitLabel
            let title = quotaShareTitle(
                driver: key.driver,
                limitLabel: label,
                limitId: key.limitId,
                modelGroup: sample?.modelGroup ?? delta?.modelGroup,
                coversAllModels: sample?.coversAllModels ?? delta?.coversAllModels ?? false,
                collidingLabels: collidingLabels
            )
            return ExperimentComparisonRow(
                id: id,
                metric: title,
                detail: quotaShareDetail(treatmentLine ?? controlLine),
                detailEpochS: (treatmentLine ?? controlLine)?.fittedAtEpochS,
                treatment: TokenUsageFormatter.quotaShareFigure(treatmentLine),
                control: TokenUsageFormatter.quotaShareFigure(controlLine),
                delta: TokenUsageFormatter.quotaShareDeltaFigure(delta),
                betterWhen: .lower
            )
        }
        if treatment?.kiroQuotaShare != nil || control?.kiroQuotaShare != nil || kiroDelta != nil {
            let kiroTreatment = treatment?.kiroQuotaShare
            let kiroControl = control?.kiroQuotaShare
            rows.append(
                ExperimentComparisonRow(
                    id: "quota-kiro",
                    metric: "% of Kiro credit allowance per merged family",
                    detail: kiroQuotaDetail(kiroTreatment ?? kiroControl),
                    treatment: TokenUsageFormatter.kiroQuotaShareFigure(kiroTreatment),
                    control: TokenUsageFormatter.kiroQuotaShareFigure(kiroControl),
                    delta: TokenUsageFormatter.kiroQuotaShareDeltaFigure(kiroDelta),
                    betterWhen: .lower
                )
            )
        }
        return rows
    }

    private static func quotaShareRowId(driver: String, limitId: String?) -> String {
        "quota-\(driver)-\(limitId ?? "none")"
    }

    private static func quotaShareTitle(
        driver: String,
        limitLabel: String?,
        limitId: String?,
        modelGroup: String?,
        coversAllModels: Bool,
        collidingLabels: Set<String>
    ) -> String {
        let label = limitLabel.flatMap { $0.isEmpty ? nil : $0 }
        let collides = label.map { collidingLabels.contains(quotaShareLabelKey(driver: driver, label: $0)) } ?? false
        let allowance: String
        if collides, let limitId, !limitId.isEmpty {
            allowance = " (\(limitId))"
        } else if let label {
            allowance = " (\(label))"
        } else {
            allowance = ""
        }
        var title = "estimated % of \(driver) weekly quota per merged family\(allowance)"
        if let note = TokenUsageFormatter.quotaModelScopeNote(coversAllModels: coversAllModels, modelGroup: modelGroup) {
            title += " [\(note)]"
        }
        return title
    }

    private static func quotaShareLabelKey(driver: String, label: String) -> String {
        "\(driver)\u{0}\(label)"
    }

    private static func quotaShareDetail(_ line: QuotaShareLine?) -> String? {
        guard let line else { return "ESTIMATE" }
        var parts = ["ESTIMATE"]
        if let fitted = line.fittedAtEpochS {
            parts.append("fitted \(FriendlyDate.dateOnly(Date(timeIntervalSince1970: TimeInterval(fitted))))")
        }
        if let rSquared = line.rSquared {
            parts.append(String(format: "R² %.3f", rSquared))
        }
        if let blocks = line.activeBlocks {
            parts.append("\(blocks) active blocks")
        }
        if !line.excludedClasses.isEmpty {
            parts.append("excludes \(line.excludedClasses.joined(separator: ", "))")
        }
        return parts.joined(separator: " · ")
    }

    private static func kiroQuotaDetail(_ share: KiroQuotaShare?) -> String? {
        var parts: [String] = []
        switch share?.allowanceSource {
        case .setting:
            parts.append("from the kiro.credit_allowance setting")
        case .providerReport:
            parts.append("plan total Kiro reported")
        case nil:
            if share?.percentPerMergedFamily == nil {
                parts.append("allowance not set")
            }
        }
        if share?.lowerBound == true {
            parts.append("lower bound: some Kiro runs recorded no main credits")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    private static func buildDriverBreakdowns(
        treatment: [DriverOutcomes],
        control: [DriverOutcomes],
        comparisons: [DriverComparison],
        primaryStage: String? = nil,
        hasRunPredicate: Bool = false
    ) -> [ExperimentDriverComparison] {
        let treatmentByDriver = Dictionary(uniqueKeysWithValues: treatment.map { ($0.driver, $0.outcomes) })
        let controlByDriver = Dictionary(uniqueKeysWithValues: control.map { ($0.driver, $0.outcomes) })
        let comparisonByDriver = Dictionary(uniqueKeysWithValues: comparisons.map { ($0.driver, $0) })
        let drivers = Set(treatmentByDriver.keys).union(controlByDriver.keys).sorted()
        return drivers.map { driver in
            let t = treatmentByDriver[driver]
            let c = controlByDriver[driver]
            let comparison = comparisonByDriver[driver]
            let deltas = comparison.flatMap { $0.comparable ? $0.deltas : nil }
            let affectedStageRuns = buildAffectedStageRunSection(
                treatment: t?.affectedStageRuns,
                control: c?.affectedStageRuns,
                deltas: deltas?.affectedStageRuns,
                hasDeltas: deltas != nil,
                hasRunPredicate: hasRunPredicate
            )
            return ExperimentDriverComparison(
                driver: driver,
                label: TokenUsageFormatter.experimentDriverLabel(driver),
                treatmentFamilies: t?.families ?? 0,
                controlFamilies: c?.families ?? 0,
                showDeltaColumn: deltas != nil,
                notComparableReason: comparison?.comparable == true ? nil : comparison?.notComparableReason,
                estimatedUsdNotComparableReason: comparison?.comparable == true
                    ? comparison?.estimatedUsdNotComparableReason
                    : nil,
                affectedStageRunTitle: affectedStageRuns.title,
                affectedStageRunSubtitle: affectedStageRuns.subtitle,
                affectedStageRunCostNotComparableReason: affectedStageRuns.costNotComparableReason,
                affectedStageRunRows: affectedStageRuns.rows,
                rows: buildOutcomeRows(treatment: t, control: c, deltas: deltas, primaryStage: primaryStage)
            )
        }
    }

    /// Fixture snapshot with mixed better / worse / zero deltas for capture
    /// and render tests. Figures are invented; they only need to format.
    static func previewSnapshotForDeltaColors() -> ExperimentComparisonSnapshot {
        func metrics(families: UInt64, merged: UInt64) -> FamilyOutcomeMetrics {
            FamilyOutcomeMetrics(
                families: families,
                mergedFamilies: merged,
                mergeRate: families > 0 ? Double(merged) / Double(families) : nil,
                ciObservedFamilies: families,
                firstAttemptCiPasses: merged,
                ciFixLoops: 2,
                revisionsBeforeMerge: 3,
                revisions: 4,
                reviewBatches: families,
                reviewFindings: 5,
                postMergeFollowups: 1,
                mergedCost: .empty,
                firstAttemptCiPassRate: families > 0 ? Double(merged) / Double(families) : nil,
                ciFixLoopsPerFamily: 0.5,
                medianCiFixLoopsPerFamily: 0.0,
                medianTimeToMergeSecs: 3_600.0,
                revisionsPerFamily: 0.5,
                revisionsPerMergedPr: 0.4,
                reviewBatchesPerPr: 1.0,
                reviewFindingsPerPr: 0.6,
                postMergeFollowupsPerMergedPr: 0.1,
                tokensPerMergedFamily: 500_000.0,
                mergedFamiliesTokensUnmeasured: 0
            )
        }
        let outcomes = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [
                ExperimentListEntry(key: "batched_search", state: "split", lane: "worker_prompt", splits: true),
            ],
            outcomes: ExperimentOutcomes(
                experiment: "batched_search",
                arms: [
                    ArmOutcomes(
                        arm: "treatment",
                        outcomes: metrics(families: 20, merged: 16),
                        byDriver: [
                            DriverOutcomes(driver: "claude", outcomes: metrics(families: 12, merged: 10)),
                            DriverOutcomes(driver: "codex", outcomes: metrics(families: 8, merged: 6)),
                        ],
                        quotaShare: [
                            QuotaShareLine(
                                driver: "claude",
                                coversAllModels: true,
                                excludedClasses: ["cache_creation"],
                                activeBlocks: 40,
                                fittedAtEpochS: 1_800_000_000,
                                limitId: "weekly:all",
                                limitLabel: "Current week (all models)",
                                modelGroup: "all models",
                                percentPerMergedFamily: 1.23,
                                rSquared: 0.91,
                                standardError: 0.04
                            ),
                            QuotaShareLine(
                                driver: "claude",
                                activeBlocks: 40,
                                fittedAtEpochS: 1_800_000_000,
                                limitId: "weekly:sonnet",
                                limitLabel: "Current week (Sonnet)",
                                modelGroup: "Sonnet",
                                percentPerMergedFamily: 2.0,
                                rSquared: 0.91,
                                standardError: 0.1
                            ),
                            QuotaShareLine(
                                driver: "codex",
                                coversAllModels: true,
                                limitId: "codex:primary",
                                limitLabel: "primary",
                                modelGroup: "codex",
                                notCalibratedReason: "too few samples: 3 blocks; 12 needed"
                            ),
                        ],
                        kiroQuotaShare: KiroQuotaShare(
                            lowerBound: true,
                            allowanceCredits: 1000,
                            allowanceSource: .providerReport,
                            percentPerMergedFamily: 1.5
                        )
                    ),
                    ArmOutcomes(
                        arm: "control",
                        outcomes: metrics(families: 18, merged: 12),
                        byDriver: [
                            DriverOutcomes(driver: "claude", outcomes: metrics(families: 10, merged: 7)),
                            DriverOutcomes(driver: "codex", outcomes: metrics(families: 8, merged: 5)),
                        ],
                        quotaShare: [
                            QuotaShareLine(
                                driver: "claude",
                                coversAllModels: true,
                                excludedClasses: ["cache_creation"],
                                activeBlocks: 40,
                                fittedAtEpochS: 1_800_000_000,
                                limitId: "weekly:all",
                                limitLabel: "Current week (all models)",
                                modelGroup: "all models",
                                percentPerMergedFamily: 0.80,
                                rSquared: 0.91,
                                standardError: 0.03
                            ),
                            QuotaShareLine(
                                driver: "claude",
                                activeBlocks: 40,
                                fittedAtEpochS: 1_800_000_000,
                                limitId: "weekly:sonnet",
                                limitLabel: "Current week (Sonnet)",
                                modelGroup: "Sonnet",
                                percentPerMergedFamily: 1.5,
                                rSquared: 0.91,
                                standardError: 0.08
                            ),
                            QuotaShareLine(
                                driver: "codex",
                                coversAllModels: true,
                                limitId: "codex:primary",
                                limitLabel: "primary",
                                modelGroup: "codex",
                                notCalibratedReason: "too few samples: 3 blocks; 12 needed"
                            ),
                        ],
                        kiroQuotaShare: KiroQuotaShare(
                            allowanceCredits: 1000,
                            allowanceSource: .providerReport,
                            percentPerMergedFamily: 0.4
                        )
                    ),
                ],
                comparable: true,
                minComparableFamilies: 15,
                deltas: ExperimentOutcomeDeltas(
                    mergeRate: 0.133,
                    firstAttemptCiPassRate: -0.08,
                    ciFixLoopsPerFamily: -0.4,
                    medianCiFixLoopsPerFamily: 0.0,
                    medianTimeToMergeSecs: 900.0,
                    revisionsPerFamily: -0.3,
                    revisionsPerMergedPr: 0.2,
                    reviewBatchesPerPr: 0.0,
                    reviewFindingsPerPr: -0.5,
                    postMergeFollowupsPerMergedPr: 0.15,
                    tokensPerMergedFamily: 80_000.0
                ),
                byDriver: [
                    DriverComparison(
                        driver: "claude",
                        comparable: true,
                        deltas: ExperimentOutcomeDeltas(mergeRate: 0.1, ciFixLoopsPerFamily: -0.2)
                    ),
                    DriverComparison(driver: "codex", comparable: false, notComparableReason: "fixture"),
                ],
                quotaShareDeltas: [
                    QuotaShareDelta(
                        driver: "claude",
                        coversAllModels: true,
                        excludedClasses: ["cache_creation"],
                        limitId: "weekly:all",
                        limitLabel: "Current week (all models)",
                        modelGroup: "all models",
                        percentPerMergedFamily: 0.43,
                        standardError: 0.05
                    ),
                    QuotaShareDelta(
                        driver: "claude",
                        limitId: "weekly:sonnet",
                        limitLabel: "Current week (Sonnet)",
                        modelGroup: "Sonnet",
                        percentPerMergedFamily: 0.5,
                        standardError: 0.13
                    ),
                    QuotaShareDelta(
                        driver: "codex",
                        coversAllModels: true,
                        limitId: "codex:primary",
                        limitLabel: "primary",
                        modelGroup: "codex",
                        notCalibratedReason: "too few samples: 3 blocks; 12 needed"
                    ),
                ],
                kiroQuotaShareDelta: KiroQuotaShareDelta(
                    notComparableReason: "the treatment arm has Kiro runs without recorded main credits"
                )
            )
        )
        return buildExperiment(
            key: "batched_search",
            usageReport: nil,
            outcomesReport: outcomes,
            estimateUsd: false
        )
    }
}
