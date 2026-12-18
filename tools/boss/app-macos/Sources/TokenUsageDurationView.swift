import SwiftUI

/// Format helpers for engine-computed duration statistics. Quantiles and
/// coverage counts are never recomputed here; each call formats one field.
extension TokenUsageFormatter {
    static func durationMetricLabel(_ metric: DurationMetric) -> String {
        switch metric {
        case .rawWall: return "raw wall (includes sleep)"
        case .wallExclSleep: return "wall excluding sleep"
        case .wallExclSleepAndEngineDown: return "wall excluding sleep/down (diag)"
        case .completeActive: return "complete active (raw)"
        case .sleepCleanActive: return "sleep-clean active"
        case .censoredAge: return "ongoing age"
        }
    }

    static func durationMs(_ value: Double?, unknownReason: String = "unknown") -> Figure {
        guard let value, value.isFinite, value >= 0 else {
            return .unknown(unknownReason)
        }
        let secs = (value / 1000.0).rounded()
        if secs == 0 {
            return .known("0s")
        }
        return .known(unsignedDurationSeconds(UInt64(secs)))
    }

    static func signedDurationMs(_ value: Double?) -> Figure {
        guard let value, value.isFinite else { return .unknown("unknown") }
        return signedDurationSecondsDelta(value / 1000.0)
    }

    /// Median, p90 and mean of one engine-computed statistic. No samples
    /// stay unknown rather than becoming `0s`. Individual missing quantiles
    /// print `unknown`, matching `boss cost`.
    static func durationDistribution(_ stat: DurationStatistic) -> Figure {
        if stat.medianMs == nil && stat.p90Ms == nil && stat.meanMs == nil {
            return .unknown("no measured samples")
        }
        return .known(
            "median \(durationMsOrUnknown(stat.medianMs)), p90 \(durationMsOrUnknown(stat.p90Ms)), mean \(durationMsOrUnknown(stat.meanMs))"
        )
    }

    /// CLI `format_optional_duration_ms`: a present value, or `unknown`.
    static func durationMsOrUnknown(_ value: Double?) -> String {
        let figure = durationMs(value)
        return figure.isUnknown ? "unknown" : figure.text
    }

    static func durationCoverage(_ coverage: DurationCoverage) -> String {
        let excluded = coverage.excluded > 0
            ? ", \(coverage.excluded) excluded (sleep overlap)"
            : ""
        return "\(coverage.measured) measured / \(coverage.eligible) eligible\(excluded); \(coverage.missing) missing, \(coverage.partial) partial, \(coverage.unsupported) unsupported, \(coverage.invalid) invalid; \(coverage.censored) censored, \(coverage.neverStarted) never started, \(coverage.pending) pending"
    }

    static func durationShare(_ value: Double?) -> Figure {
        ratePercent(value, unknownReason: "unknown")
    }

    static func durationRelativeChange(_ value: Double?) -> String {
        guard let value, value.isFinite else {
            return "unknown (zero control median)"
        }
        return String(format: "%+.1f%%", value * 100.0)
    }

    static func durationCorrection(_ correction: DurationCorrection) -> String {
        let point = correction.pointMs.map { "\($0)" } ?? "unknown"
        return "\(correction.quality.rawValue); point \(point) ms; bounds \(durationTimingBounds(correction.lowerBoundMs, correction.upperBoundMs)) ms"
    }

    /// Engine-reported bounds, printed as a range only when both ends exist.
    /// Missing evidence stays unknown rather than becoming `[0, 0]`.
    static func durationTimingBounds(_ lower: UInt64?, _ upper: UInt64?) -> String {
        if let lower, let upper {
            return "[\(lower), \(upper)]"
        }
        return "unknown"
    }

    /// One execution's active-timing evidence, matching the CLI's
    /// `active timing:` diagnostic. No quantities are derived here.
    static func executionActiveTiming(_ timing: ExecutionActiveTiming) -> String {
        let raw = timing.rawActiveMs.map { "\($0) ms" } ?? "unknown"
        let completeness: String
        if timing.complete {
            completeness = "complete"
        } else if timing.turnsIncomplete > 0 {
            completeness = "incomplete (\(timing.turnsIncomplete) incomplete turn(s))"
        } else {
            completeness = "incomplete"
        }
        var parts = [
            "raw \(raw)",
            completeness,
            "sleep_overlap \(timing.sleepOverlap.rawValue)",
        ]
        if timing.subagentsIncomplete {
            parts.append("subagents incomplete")
        }
        var turns = [
            "\(timing.turnsMeasured) measured (\(timing.turnsSleepClean) clean, \(timing.turnsSleepOverlapConfirmed) sleep, \(timing.turnsSleepOverlapUnknown) unknown)",
        ]
        if timing.turnsNested > 0 {
            turns.append("\(timing.turnsNested) nested")
        }
        if timing.turnsAbsentBounds > 0 {
            turns.append("\(timing.turnsAbsentBounds) absent bounds")
        }
        if timing.turnsPartialSleepBracket > 0 {
            turns.append("\(timing.turnsPartialSleepBracket) partial sleep bracket")
        }
        parts.append("turns: \(turns.joined(separator: ", "))")
        if !timing.unknownReasons.isEmpty {
            parts.append("reasons: \(timing.unknownReasons.map(\.rawValue).joined(separator: ", "))")
        }
        return parts.joined(separator: "; ")
    }

    /// Per-group / report-level active-timing uncertainty, shared by the
    /// Breakdown and Experiments duration surfaces.
    static func activeTimingSummary(_ summary: ActiveTimingSummary) -> String {
        var parts = [
            "\(summary.executionsSleepClean) sleep-clean",
            "\(summary.executionsSleepOverlapConfirmed) sleep-overlap confirmed (excluded from sleep-clean)",
            "\(summary.executionsSleepOverlapUnknown) sleep-overlap unknown",
        ]
        if summary.executionsIncompleteTurns > 0 {
            parts.append("\(summary.executionsIncompleteTurns) incomplete turns (\(summary.turnsIncomplete) turn(s))")
        }
        var turns: [String] = []
        if summary.turnsAbsentBounds > 0 {
            turns.append("\(summary.turnsAbsentBounds) absent bounds")
        }
        if summary.turnsPartialSleepBracket > 0 {
            turns.append("\(summary.turnsPartialSleepBracket) partial sleep bracket")
        }
        if summary.turnsNested > 0 {
            turns.append("\(summary.turnsNested) nested")
        }
        if turns.isEmpty {
            return "Active timing: \(parts.joined(separator: ", "))"
        }
        return "Active timing: \(parts.joined(separator: ", ")) (turns: \(turns.joined(separator: ", ")))"
    }

    static func durationWindowBasisLabel(_ basis: DurationWindowBasis) -> String {
        switch basis {
        case .executionFirstStart: return "execution first start"
        }
    }

    static func durationSampleUnitLabel(_ unit: DurationSampleUnit) -> String {
        switch unit {
        case .execution: return "execution"
        }
    }
}

/// Expandable duration block for the Breakdown tab. Shows engine-computed
/// wall and active distributions with coverage; missing reports stay
/// "not reported" rather than zeros.
struct TokenUsageDurationDetailView: View {
    let report: ExecutionDurationReport?
    var initiallyExpanded: Bool = false

    @State private var expanded: Bool

    /// Upper bound for the expanded duration body. The body is detailed
    /// enough to push the Breakdown table and footer off a minimum-height
    /// window, so it scrolls inside this bound instead of growing the window.
    static let expandedDetailMaxHeight: CGFloat = 320

    init(report: ExecutionDurationReport?, initiallyExpanded: Bool = false) {
        self.report = report
        self.initiallyExpanded = initiallyExpanded
        _expanded = State(initialValue: initiallyExpanded)
    }

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            detail
                .padding(.top, 6)
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text("Duration")
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Text(summary)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .disclosureGroupStyle(.fullRow)
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .accessibilityIdentifier("token-usage-duration")
    }

    private var summary: String {
        Self.summary(for: report)
    }

    static func summary(for report: ExecutionDurationReport?) -> String {
        guard let report else { return "not reported" }
        if let reason = report.unavailableReason, !reason.isEmpty {
            return reason
        }
        let wall = TokenUsageFormatter.durationMs(report.wall.medianMs)
        let active = TokenUsageFormatter.durationMs(report.completeActive.medianMs)
        let wallText = wall.isUnknown ? wall.display : wall.text
        let activeText = active.isUnknown ? active.display : active.text
        let wallCoverage = "\(report.wall.coverage.measured)/\(report.wall.coverage.eligible)"
        let activeCoverage = "\(report.completeActive.coverage.measured)/\(report.completeActive.coverage.eligible)"
        return "Wall median \(wallText) (\(wallCoverage)) · Active median \(activeText) (\(activeCoverage))"
    }

    @ViewBuilder
    private var detail: some View {
        if let report {
            ScrollView {
                TokenUsageDurationReportBody(report: report)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: Self.expandedDetailMaxHeight)
        } else {
            Text("Duration not reported by this engine. Older engines omit this object; figures stay unknown rather than zero.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

struct TokenUsageDurationReportBody: View {
    let report: ExecutionDurationReport

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("One \(TokenUsageFormatter.durationSampleUnitLabel(report.sampleUnit)) per sample. Window: \(TokenUsageFormatter.durationWindowBasisLabel(report.windowBasis)). Raw wall includes host sleep.")
                .font(.caption)
                .foregroundStyle(.secondary)
            if let reason = report.unavailableReason, !reason.isEmpty {
                Text("Unavailable: \(reason)")
                    .font(.callout)
                    .foregroundStyle(.orange)
                notes
            } else {
                metricRow(label: "Raw wall", stat: report.wall)
                metricRow(label: "Complete active (raw)", stat: report.completeActive)
                optionalMetric(
                    label: "Sleep-clean active (complete, unflagged)",
                    stat: report.sleepCleanActive,
                    missing: "not reported (no turn-timing evidence)"
                )
                if let summary = report.activeTiming {
                    Text(TokenUsageFormatter.activeTimingSummary(summary))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if report.wall.coverage.censored > 0 || report.censoredAge.coverage.eligible > 0 {
                    metricRow(
                        label: "Censored age (still running)",
                        stat: report.censoredAge,
                        extra: "\(report.censoredAge.coverage.measured) measured / \(report.censoredAge.coverage.eligible) running, \(report.censoredAge.coverage.invalid) invalid"
                    )
                }
                optionalMetric(
                    label: "Wall, excluding host sleep",
                    stat: report.wallExclHostSleep,
                    missing: "not reported (no host-timing evidence)"
                )
                optionalMetric(
                    label: "Wall, excluding sleep and engine downtime (diagnostic)",
                    stat: report.wallExclSleepAndEngineDown,
                    missing: "not reported (no host-timing evidence)"
                )
                if let since = report.hostTimingSinceEpochS {
                    Text("Host-timing coverage starts \(TokenUsageFormatter.localTimestampString(epochS: since)); earlier history is unknown.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .help(FriendlyDate.absolute(epochSeconds: since) ?? "")
                }
                ForEach(report.caveats, id: \.code) { caveat in
                    Text("Caveat \(caveat.code): \(caveat.executions) execution(s)")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                if !report.outcomes.isEmpty {
                    Text("By outcome")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    ForEach(report.outcomes, id: \.endReason) { outcome in
                        VStack(alignment: .leading, spacing: 2) {
                            Text("\(outcome.endReasonLabel) (\(outcome.endReason)): \(outcome.executions) exec(s); wall \(TokenUsageFormatter.durationDistribution(outcome.wall).display)")
                                .font(.caption.monospacedDigit())
                            Text(TokenUsageFormatter.durationCoverage(outcome.wall.coverage))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                if !report.groups.isEmpty {
                    Text("By launch driver × stage × kind × arm")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    ForEach(Array(report.groups.enumerated()), id: \.offset) { _, group in
                        durationGroup(group)
                    }
                }
                timingDiagnostics
                notes
            }
        }
    }

    private var notes: some View {
        ForEach(report.notes, id: \.code) { note in
            let prose = FriendlyDateProse(note.detail)
            Text("NOTE (\(note.code)): \(prose.text)")
                .help(prose.help)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    @ViewBuilder
    private var timingDiagnostics: some View {
        if !report.timing.isEmpty {
            Text("Correction diagnostics (bounds in ms; second-granularity execution timestamps)")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(report.timing.prefix(10), id: \.executionId) { row in
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(row.executionId) / host \(row.timing.hostId): raw \(row.executionWallMs) ms; covered \(row.timing.coveredMs) ms, uncovered \(row.timing.uncoveredMs) ms; resolution \(row.timing.resolutionMs) ms")
                        .font(.caption.monospacedDigit())
                    Text("sleep-excluded: \(TokenUsageFormatter.durationCorrection(row.timing.wallExclSleep))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("sleep-and-engine-down-excluded: \(TokenUsageFormatter.durationCorrection(row.timing.wallExclSleepAndEngineDown))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("engine unavailable: \(TokenUsageFormatter.durationTimingBounds(row.timing.engineUnavailableMinMs, row.timing.engineUnavailableMaxMs)) ms (before overlap union; diagnostic, not worker inactivity)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if let activeTiming = row.activeTiming {
                        Text("active timing: \(TokenUsageFormatter.executionActiveTiming(activeTiming))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            let total = report.timingTotal.map(Int.init) ?? report.timing.count
            if total > 10 {
                Text("… \(total - 10) more execution(s) omitted")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func metricRow(label: String, stat: DurationStatistic, extra: String? = nil) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(alignment: .firstTextBaseline) {
                Text(label)
                    .font(.callout.weight(.semibold))
                Spacer()
                Text(TokenUsageFormatter.durationDistribution(stat).display)
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(TokenUsageFormatter.durationDistribution(stat).isUnknown ? .secondary : .primary)
            }
            Text(extra ?? TokenUsageFormatter.durationCoverage(stat.coverage))
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    @ViewBuilder
    private func optionalMetric(label: String, stat: DurationStatistic?, missing: String) -> some View {
        if let stat {
            metricRow(label: label, stat: stat)
        } else {
            HStack(alignment: .firstTextBaseline) {
                Text(label)
                    .font(.callout.weight(.semibold))
                Spacer()
                Text("— \(missing)")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func durationGroup(_ group: ExecutionDurationGroup) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("\(group.displayDriver) / \(group.pipelineStage) / \(group.executionKind) / \(group.experimentArm)")
                .font(.caption.weight(.semibold))
            ForEach(Array(group.statistics.enumerated()), id: \.offset) { _, stat in
                Text("\(TokenUsageFormatter.durationMetricLabel(stat.metric)): \(TokenUsageFormatter.durationDistribution(stat).display)")
                    .font(.caption.monospacedDigit())
                Text(TokenUsageFormatter.durationCoverage(stat.coverage))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if let summary = group.activeTiming {
                Text(TokenUsageFormatter.activeTimingSummary(summary))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ForEach(group.outcomes, id: \.endReason) { outcome in
                Text("outcome \(outcome.endReason): \(outcome.executions) exec(s); wall \(TokenUsageFormatter.durationDistribution(outcome.wall).display) (\(TokenUsageFormatter.durationCoverage(outcome.wall.coverage)))")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.leading, 8)
    }
}

/// Experiments-tab card for actual-driver duration and operational guardrails.
struct TokenUsageExperimentDurationView: View {
    let availability: ExperimentDurationAvailability

    init(availability: ExperimentDurationAvailability) {
        self.availability = availability
    }

    /// Fixture / capture convenience: a nil object means the engine reply
    /// simply omitted it.
    init(outcomes: ExperimentExecutionOutcomes?) {
        self.availability = outcomes.map(ExperimentDurationAvailability.reported) ?? .olderEngine
    }

    var body: some View {
        ExperimentSectionCard {
            VStack(alignment: .leading, spacing: 10) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Execution duration")
                        .font(.headline)
                    Text("Actual launch driver × stage × kind × arm. Family outcomes above use the family's first launch driver.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                switch availability {
                case .reported(let outcomes):
                    populated(outcomes)
                case .loading:
                    Text("Loading execution duration from the engine…")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                case .failed(let message):
                    Text("Execution duration could not be loaded: \(message)")
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                case .olderEngine:
                    Text("Duration not reported by this engine. Older engines omit this object; figures stay unknown rather than zero.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                case .pending:
                    Text("Execution duration is waiting for the experiment outcomes reply.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .accessibilityIdentifier("token-usage-experiment-duration")
    }

    @ViewBuilder
    private func populated(_ outcomes: ExperimentExecutionOutcomes) -> some View {
        Text("\(outcomes.basis) v\(outcomes.version) (as of \(TokenUsageFormatter.localTimestampString(epochS: outcomes.report.asOfEpochS)))")
            .font(.caption.monospacedDigit())
            .foregroundStyle(.secondary)
            .help(FriendlyDate.absolute(epochSeconds: outcomes.report.asOfEpochS) ?? "")
        Text("Window: \(TokenUsageFormatter.durationWindowBasisLabel(outcomes.report.windowBasis)). Guardrail instrumentation since: \(outcomes.guardrailsSinceEpochS.map { TokenUsageFormatter.localTimestampString(epochS: $0) } ?? "unknown").")
            .font(.caption)
            .foregroundStyle(.secondary)
            .help(FriendlyDate.absolute(epochSeconds: outcomes.guardrailsSinceEpochS) ?? "")
        Text("Host-timing coverage starts \(outcomes.report.hostTimingSinceEpochS.map { TokenUsageFormatter.localTimestampString(epochS: $0) } ?? "unknown"); earlier history is unknown.")
            .font(.caption)
            .foregroundStyle(.secondary)
            .help(FriendlyDate.absolute(epochSeconds: outcomes.report.hostTimingSinceEpochS) ?? "")
        ForEach(outcomes.report.caveats, id: \.code) { caveat in
            Text("Caveat \(caveat.code): \(caveat.executions) execution(s)")
                .font(.caption)
                .foregroundStyle(.orange)
        }
        Text("Deltas require \(outcomes.minMeasuredFamilies) distinct measured families per arm and at least \(String(format: "%.0f", 100.0 * (1.0 - outcomes.maxUnmeasuredShare)))% measured / started executions, including ongoing executions in the coverage denominator.")
            .font(.caption)
            .foregroundStyle(.secondary)
        metricLine("Ongoing execution age", outcomes.report.censoredAge)
        ForEach(outcomes.exclusions, id: \.reason) { exclusion in
            Text("Cohort exclusion \(exclusion.reason): \(exclusionCounts(exclusion))")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        ForEach(Array(outcomes.groups.enumerated()), id: \.offset) { _, group in
            experimentGroup(group)
        }
        ForEach(Array(outcomes.comparisons.enumerated()), id: \.offset) { _, delta in
            deltaLine(delta)
        }
        ForEach(outcomes.report.notes, id: \.code) { note in
            let prose = FriendlyDateProse(note.detail)
            Text("NOTE (\(note.code)): \(prose.text)")
                .help(prose.help)
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        Text("Raw wall includes sleep and all waits. Sleep-excluded wall is separate; engine-down-excluded wall is diagnostic only. Active time is not the blocking-waits guardrail. Missing measurements never enter quantiles as zero.")
            .font(.caption)
            .foregroundStyle(.secondary)
    }

    private func exclusionCounts(_ exclusion: ExperimentCohortExclusion) -> String {
        var parts: [String] = []
        if exclusion.families > 0 { parts.append("\(exclusion.families) families") }
        if exclusion.executions > 0 { parts.append("\(exclusion.executions) executions") }
        return parts.isEmpty ? "none" : parts.joined(separator: ", ")
    }

    private func experimentGroup(_ group: ExperimentExecutionGroup) -> some View {
        let d = group.duration
        return VStack(alignment: .leading, spacing: 4) {
            Text("\(d.displayDriver) · \(d.pipelineStage) · \(d.executionKind) · \(d.experimentArm)")
                .font(.callout.weight(.semibold))
            ForEach(Array(group.statistics.enumerated()), id: \.offset) { _, stat in
                let families = group.measuredFamilyCount(for: stat.metric)
                Text("\(TokenUsageFormatter.durationMetricLabel(stat.metric)): \(TokenUsageFormatter.durationDistribution(stat).display) · \(families) measured families")
                    .font(.caption.monospacedDigit())
                Text(TokenUsageFormatter.durationCoverage(stat.coverage))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if let summary = d.activeTiming {
                Text(TokenUsageFormatter.activeTimingSummary(summary))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            let g = group.guardrails
            Text("Guardrails: \(g.instrumentedExecutions) instrumented started executions (\(g.ongoingInstrumentedExecutions) ongoing); \(g.uninstrumentedExecutions) started before/without instrumentation")
                .font(.caption)
                .foregroundStyle(.secondary)
            Text("Reaped executions: \(g.covered.executionsReaped)/\(g.instrumentedExecutions) (\(TokenUsageFormatter.durationShare(g.staleReapRate).text)); stale-reap events \(g.covered.staleReaps); cleanup failures \(g.covered.cleanupFailures)")
                .font(.caption.monospacedDigit())
            Text("Expired waits: \(g.covered.waitsExpired)/\(g.covered.waitsDeclared) declared waits (\(TokenUsageFormatter.durationShare(g.waitExpiryRate).text)); affected executions \(g.covered.executionsWaitExpired)/\(g.instrumentedExecutions) (\(TokenUsageFormatter.durationShare(g.waitExpiredExecutionRate).text))")
                .font(.caption.monospacedDigit())
            if g.observed != g.covered {
                Text("All persisted observations, including old executions: \(g.observed.staleReaps) reaps, \(g.observed.waitsExpired) expiry events, \(g.observed.waitsDeclared) declared waits, \(g.observed.cleanupFailures) cleanup failures; old executions do not enter rates")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.top, 4)
    }

    @ViewBuilder
    private func deltaLine(_ delta: ExperimentDurationDelta) -> some View {
        let label = "\(delta.driver) · \(delta.pipelineStage) · \(delta.executionKind) · \(TokenUsageFormatter.durationMetricLabel(delta.metric))"
        if let reason = delta.notComparableReason {
            Text("Delta \(label): not comparable: \(reason)")
                .font(.caption)
                .foregroundStyle(.orange)
        } else {
            let relative = TokenUsageFormatter.durationRelativeChange(delta.medianRelativeChange)
            Text("Delta \(label): median \(TokenUsageFormatter.signedDurationMs(delta.medianMs).display) (\(relative)), p90 \(TokenUsageFormatter.signedDurationMs(delta.p90Ms).display), mean \(TokenUsageFormatter.signedDurationMs(delta.meanMs).display); measured families treatment/control \(delta.treatmentMeasuredFamilies)/\(delta.controlMeasuredFamilies)")
                .font(.caption.monospacedDigit())
        }
    }

    private func metricLine(_ label: String, _ stat: DurationStatistic) -> some View {
        Text("\(label): \(TokenUsageFormatter.durationDistribution(stat).display)")
            .font(.caption.monospacedDigit())
    }
}

// MARK: - Capture / test fixtures

enum TokenUsageDurationFixtures {
    static func emptyStatistic(_ metric: DurationMetric, eligible: UInt32 = 0) -> DurationStatistic {
        DurationStatistic(
            coverage: DurationCoverage(eligible: eligible, missing: eligible),
            metric: metric
        )
    }

    static func measuredStatistic(
        _ metric: DurationMetric,
        medianMs: Double,
        p90Ms: Double,
        meanMs: Double,
        measured: UInt32,
        eligible: UInt32,
        missing: UInt32 = 0,
        partial: UInt32 = 0,
        censored: UInt32 = 0,
        excluded: UInt32 = 0,
        unsupported: UInt32 = 0,
        invalid: UInt32 = 0,
        neverStarted: UInt32 = 0,
        pending: UInt32 = 0
    ) -> DurationStatistic {
        DurationStatistic(
            coverage: DurationCoverage(
                censored: censored,
                eligible: eligible,
                excluded: excluded,
                invalid: invalid,
                measured: measured,
                missing: missing,
                neverStarted: neverStarted,
                partial: partial,
                pending: pending,
                unsupported: unsupported
            ),
            metric: metric,
            meanMs: meanMs,
            medianMs: medianMs,
            p90Ms: p90Ms,
            sumMs: Int64(meanMs * Double(measured))
        )
    }

    static func mixedDriversReport() -> ExecutionDurationReport {
        let wall = measuredStatistic(
            .rawWall, medianMs: 90_000_000, p90Ms: 108_000_000, meanMs: 72_000_000,
            measured: 8, eligible: 10, missing: 1, censored: 1
        )
        let active = measuredStatistic(
            .completeActive, medianMs: 1_260_000, p90Ms: 1_800_000, meanMs: 1_500_000,
            measured: 6, eligible: 10, missing: 2, partial: 1, censored: 1, unsupported: 1
        )
        let sleep = measuredStatistic(
            .wallExclSleep, medianMs: 3_600_000, p90Ms: 7_200_000, meanMs: 4_000_000,
            measured: 4, eligible: 10, missing: 5, partial: 1, censored: 1
        )
        let down = measuredStatistic(
            .wallExclSleepAndEngineDown, medianMs: 3_500_000, p90Ms: 7_000_000, meanMs: 3_800_000,
            measured: 3, eligible: 10, missing: 6, partial: 1, censored: 1
        )
        let sleepClean = measuredStatistic(
            .sleepCleanActive, medianMs: 1_200_000, p90Ms: 1_500_000, meanMs: 1_250_000,
            measured: 3, eligible: 10, missing: 4, censored: 1, excluded: 2
        )
        let censored = measuredStatistic(
            .censoredAge, medianMs: 600_000, p90Ms: 600_000, meanMs: 600_000,
            measured: 1, eligible: 1, censored: 1
        )
        let claudeWall = measuredStatistic(
            .rawWall, medianMs: 7_200_000, p90Ms: 10_800_000, meanMs: 8_000_000,
            measured: 5, eligible: 6, missing: 1
        )
        let codexWall = measuredStatistic(
            .rawWall, medianMs: 90_000_000, p90Ms: 90_000_000, meanMs: 90_000_000,
            measured: 3, eligible: 4, missing: 1, censored: 1
        )
        let sleepUncertainty = DurationCorrection(
            quality: .partial, pointMs: nil, lowerBoundMs: 1_000, upperBoundMs: 120_000
        )
        return ExecutionDurationReport(
            asOfEpochS: 1_800_000_000,
            completeActive: active,
            wall: wall,
            caveats: [DurationCaveatCount(code: "clock_discontinuity", executions: 1)],
            censoredAge: censored,
            groups: [
                ExecutionDurationGroup(
                    completeActive: active,
                    driver: "claude",
                    executionKind: "task_implementation",
                    experimentArm: "treatment",
                    pipelineStage: "filed_work",
                    wall: claudeWall,
                    wallExclHostSleep: sleep,
                    sleepCleanActive: sleepClean,
                    activeTiming: ActiveTimingSummary(
                        executionsSleepClean: 3,
                        executionsSleepOverlapConfirmed: 1,
                        executionsSleepOverlapUnknown: 2,
                        turnsAbsentBounds: 4,
                        turnsPartialSleepBracket: 1
                    ),
                    driverLabel: "claude"
                ),
                ExecutionDurationGroup(
                    completeActive: emptyStatistic(.completeActive, eligible: 4),
                    driver: "codex",
                    executionKind: "task_implementation",
                    experimentArm: "control",
                    pipelineStage: "filed_work",
                    wall: codexWall,
                    driverLabel: "codex"
                ),
            ],
            notes: [UsageNote(code: "duration_window", detail: "Selected by first execution start.")],
            wallExclHostSleep: sleep,
            wallExclSleepAndEngineDown: down,
            sleepCleanActive: sleepClean,
            activeTiming: ActiveTimingSummary(
                executionsSleepClean: 3,
                executionsSleepOverlapConfirmed: 1,
                executionsSleepOverlapUnknown: 4,
                turnsAbsentBounds: 8,
                turnsNested: 2
            ),
            hostTimingSinceEpochS: 1_799_000_000,
            timing: [
                ExecutionDurationTimingRow(
                    executionId: "exec_seed_sleep",
                    executionWallMs: 3_600_000,
                    timing: ExecutionDurationTiming(
                        hostId: "local",
                        coverageStartEpochS: 1_799_000_000,
                        coveredMs: 3_000_000,
                        uncoveredMs: 600_000,
                        resolutionMs: 1_000,
                        wallExclSleep: sleepUncertainty,
                        wallExclSleepAndEngineDown: DurationCorrection(
                            quality: .uncertainExit, pointMs: nil, lowerBoundMs: 0, upperBoundMs: 180_000
                        ),
                        engineUnavailableMinMs: 0,
                        engineUnavailableMaxMs: 60_000
                    ),
                    activeTiming: ExecutionActiveTiming(
                        complete: true,
                        sleepOverlap: .unknown,
                        turnsMeasured: 4,
                        turnsPartialSleepBracket: 1,
                        unknownReasons: [.partialSleepBracket],
                        rawActiveMs: 1_200_000
                    )
                ),
            ]
        )
    }

    static func partialCoverageReport() -> ExecutionDurationReport {
        ExecutionDurationReport(
            asOfEpochS: 1_800_000_000,
            completeActive: measuredStatistic(
                .completeActive, medianMs: 30_000, p90Ms: 45_000, meanMs: 32_000,
                measured: 2, eligible: 8, missing: 4, partial: 2
            ),
            wall: measuredStatistic(
                .rawWall, medianMs: 120_000, p90Ms: 180_000, meanMs: 130_000,
                measured: 5, eligible: 8, missing: 2, partial: 1
            ),
            censoredAge: emptyStatistic(.censoredAge),
            groups: [
                ExecutionDurationGroup(
                    completeActive: measuredStatistic(
                        .completeActive, medianMs: 30_000, p90Ms: 45_000, meanMs: 32_000,
                        measured: 2, eligible: 8, missing: 4, partial: 2
                    ),
                    driver: "claude",
                    executionKind: "task_implementation",
                    experimentArm: "(none)",
                    pipelineStage: "filed_work",
                    wall: measuredStatistic(
                        .rawWall, medianMs: 120_000, p90Ms: 180_000, meanMs: 130_000,
                        measured: 5, eligible: 8, missing: 2, partial: 1
                    )
                ),
            ]
        )
    }

    static func emptySamplesReport() -> ExecutionDurationReport {
        ExecutionDurationReport(
            asOfEpochS: 1_800_000_000,
            completeActive: emptyStatistic(.completeActive, eligible: 4),
            wall: emptyStatistic(.rawWall, eligible: 4),
            censoredAge: emptyStatistic(.censoredAge),
            notes: [UsageNote(code: "no_duration_samples", detail: "No completed executions in this window.")]
        )
    }

    static func unavailableReport() -> ExecutionDurationReport {
        ExecutionDurationReport(
            asOfEpochS: 1_800_000_000,
            completeActive: emptyStatistic(.completeActive),
            wall: emptyStatistic(.rawWall),
            censoredAge: emptyStatistic(.censoredAge),
            notes: [UsageNote(code: "model_filter", detail: "Model filter does not define an execution cohort.")],
            unavailableReason: "model filter does not define an unambiguous execution cohort"
        )
    }

    static func experimentOutcomes() -> ExperimentExecutionOutcomes {
        let report = mixedDriversReport()
        let wall = report.wall
        let active = report.completeActive
        return ExperimentExecutionOutcomes(
            basis: "execution_first_start/family_enrolled_affected_stage/actual_execution_driver",
            version: 1,
            comparisons: [
                ExperimentDurationDelta(
                    driver: "claude",
                    executionKind: "task_implementation",
                    metric: .rawWall,
                    pipelineStage: "filed_work",
                    controlMeasuredFamilies: 20,
                    treatmentMeasuredFamilies: 18,
                    meanMs: -5_000,
                    medianMs: 10_000,
                    medianRelativeChange: 0.25,
                    p90Ms: 20_000
                ),
                ExperimentDurationDelta(
                    driver: "claude",
                    executionKind: "task_implementation",
                    metric: .completeActive,
                    pipelineStage: "filed_work",
                    controlMeasuredFamilies: 20,
                    treatmentMeasuredFamilies: 18,
                    meanMs: 0,
                    medianMs: 10_000,
                    p90Ms: 0
                ),
                ExperimentDurationDelta(
                    driver: "claude",
                    executionKind: "task_implementation",
                    metric: .wallExclSleep,
                    pipelineStage: "ci_fix_revision",
                    controlMeasuredFamilies: 4,
                    treatmentMeasuredFamilies: 3,
                    notComparableReason: "treatment has 3 measured families; need 15"
                ),
            ],
            groups: [
                ExperimentExecutionGroup(
                    duration: ExecutionDurationGroup(
                        completeActive: active,
                        driver: "claude",
                        executionKind: "task_implementation",
                        experimentArm: "treatment",
                        pipelineStage: "filed_work",
                        wall: wall,
                        driverLabel: "claude"
                    ),
                    guardrails: ExecutionGuardrailStats(
                        covered: ExecutionGuardrailCounts(
                            cleanupFailures: 1,
                            executionsReaped: 2,
                            executionsWaitExpired: 3,
                            staleReaps: 2,
                            waitsDeclared: 10,
                            waitsExpired: 4
                        ),
                        instrumentedExecutions: 20,
                        observed: ExecutionGuardrailCounts(
                            cleanupFailures: 2,
                            executionsReaped: 5,
                            executionsWaitExpired: 6,
                            staleReaps: 5,
                            waitsDeclared: 18,
                            waitsExpired: 8
                        ),
                        ongoingInstrumentedExecutions: 1,
                        uninstrumentedExecutions: 4,
                        staleReapRate: 0.10,
                        waitExpiredExecutionRate: 0.15,
                        waitExpiryRate: 0.40
                    ),
                    measuredFamilies: [
                        MeasuredDurationFamilies(families: 18, metric: .rawWall),
                        MeasuredDurationFamilies(families: 12, metric: .completeActive),
                    ]
                ),
                ExperimentExecutionGroup(
                    duration: ExecutionDurationGroup(
                        completeActive: emptyStatistic(.completeActive, eligible: 3),
                        driver: "codex",
                        executionKind: "task_implementation",
                        experimentArm: "control",
                        pipelineStage: "filed_work",
                        wall: measuredStatistic(
                            .rawWall, medianMs: 60_000, p90Ms: 60_000, meanMs: 60_000,
                            measured: 1, eligible: 3, missing: 2, censored: 1
                        ),
                        driverLabel: "codex"
                    ),
                    guardrails: ExecutionGuardrailStats(uninstrumentedExecutions: 4),
                    measuredFamilies: [MeasuredDurationFamilies(families: 1, metric: .rawWall)]
                ),
            ],
            maxUnmeasuredShare: 0.05,
            minMeasuredFamilies: 15,
            report: report,
            exclusions: [
                ExperimentCohortExclusion(reason: "family_mixed_or_unknown_arm", families: 4, executions: 9),
            ]
        )
    }
}
