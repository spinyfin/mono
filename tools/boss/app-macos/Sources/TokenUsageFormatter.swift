import Foundation

/// The only place the Token Usage window turns engine figures into
/// display strings. Token arithmetic stays in the engine; the only
/// numeric work here is grouping separators, USD rounding, and
/// converting `agent_active_ms` into hours and minutes.
enum TokenUsageFormatter {
    static func activeTime(ms: Int64?, measuredRuns: UInt32?, totalRuns: UInt32) -> String {
        let coverage = measuredRuns.map { "\($0)/\(totalRuns) runs" } ?? "coverage unknown"
        return "\(duration(ms: ms)) (\(coverage))"
    }

    struct Figure: Equatable, Sendable {
        var text: String
        var annotation: String?
        var isUnknown: Bool
        var isZero: Bool

        static func known(_ text: String, annotation: String? = nil) -> Figure {
            Figure(text: text, annotation: annotation, isUnknown: false, isZero: text == "0")
        }

        static func unknown(_ annotation: String) -> Figure {
            Figure(text: "—", annotation: annotation, isUnknown: true, isZero: false)
        }

        var display: String {
            if let annotation, !annotation.isEmpty {
                return "\(text) \(annotation)"
            }
            return text
        }
    }

    // MARK: - Token classes (per cell)

    /// One token class on a run. A missing class on a measured or partial
    /// run is "unknown" in that cell only — not a zero, and not the same
    /// as the whole run being unmeasured.
    static func tokenClass(
        _ value: Int64?,
        coverage: RunCoverage,
        spansCaptureBoundary: Bool = false,
        creditBilled: Bool = false
    ) -> Figure {
        if creditBilled {
            return .unknown("(credit-billed)")
        }
        switch coverage {
        case .unmeasured:
            return .unknown("not recorded")
        case .measured, .partial, .zero:
            guard let value else {
                return .unknown("unknown")
            }
            return .known(grouped(value), annotation: spansCaptureBoundary ? "floor" : nil)
        }
    }

    /// Unmeasured run total: never `0`. Pre-capture vs post-capture NULL
    /// is distinguished by caveat, not by rendering zero.
    static func runTotal(
        tokens: Int64?,
        coverage: RunCoverage,
        caveats: [UsageCaveat],
        inputConvention: InputConvention,
        spansCaptureBoundary: Bool = false,
        creditBilled: Bool = false
    ) -> Figure {
        if creditBilled {
            return .unknown("(credit-billed)")
        }
        switch coverage {
        case .unmeasured:
            return .unknown(unmeasuredReason(caveats: caveats))
        case .zero:
            return .known("0", annotation: spansCaptureBoundary ? "floor" : nil)
        case .measured, .partial:
            guard let tokens else {
                return .unknown(unmeasuredReason(caveats: caveats))
            }
            let isFloor = coverage == .partial || spansCaptureBoundary
            var figure = Figure.known(grouped(tokens), annotation: isFloor ? "floor" : nil)
            if inputConvention == .gross {
                figure.annotation = append(figure.annotation, "gross")
            }
            return figure
        }
    }

    // MARK: - Aggregates (task / execution / group / overall)

    static func measurementClass(
        _ value: Int64?,
        measurement: CostMeasurement,
        spansCaptureBoundary: Bool = false,
        dominantCaveat: String? = nil
    ) -> Figure {
        if measurement.runsMeasured == 0 {
            if measurement.runsExcludedCreditBilled > 0 && measurement.runsUnmeasured == 0 {
                return .unknown("(credit-billed)")
            }
            return .unknown(noMeasuredReason(measurement, dominantCaveat: dominantCaveat))
        }
        guard let value else {
            return .unknown("unknown")
        }
        return .known(grouped(value), annotation: spansCaptureBoundary ? "floor" : nil)
    }

    static func measurementTotal(
        _ measurement: CostMeasurement,
        spansCaptureBoundary: Bool = false,
        containsGross: Bool = false,
        dominantCaveat: String? = nil
    ) -> Figure {
        if measurement.runsMeasured == 0 {
            if measurement.runsExcludedCreditBilled > 0 && measurement.runsUnmeasured == 0 {
                return .unknown("(credit-billed)")
            }
            return .unknown(noMeasuredReason(measurement, dominantCaveat: dominantCaveat))
        }
        var annotation: String?
        let hasUnmeasured = measurement.runsUnmeasured > 0 || measurement.runsMeasured < measurement.tokenApplicableRuns
        if measurement.tokensPartial || hasUnmeasured || spansCaptureBoundary {
            annotation = "floor"
        }
        if containsGross {
            annotation = append(annotation, "gross")
        }
        return .known(grouped(measurement.totalTokens), annotation: annotation)
    }

    // MARK: - Call statistics (engine-computed; the app never divides)

    /// A run's own recorded count. `nil` is unknown, never a displayed zero.
    static func recordedCount(_ value: Int64?) -> Figure {
        guard let value else {
            return .unknown("not recorded")
        }
        return .known(grouped(value))
    }

    /// `rounds_per_run` from the engine. Absent when no run recorded rounds.
    static func roundsPerRun(_ calls: CallStats) -> Figure {
        guard let average = calls.roundsPerRun else {
            return .unknown("not recorded")
        }
        return .known(
            String(format: "%.1f/run", average),
            annotation: runsOver(calls.runsWithRounds)
        )
    }

    /// `tokens_per_round` from the engine. Absent when no run contributes both
    /// tokens and rounds, or total rounds is zero.
    static func tokensPerRound(_ calls: CallStats) -> Figure {
        guard let rate = calls.tokensPerRound else {
            return .unknown("not recorded")
        }
        return .known(grouped(Int64(rate.rounded())))
    }

    /// `median_first_call_context` from the engine. Absent when no run recorded a first call.
    static func medianFirstCallContext(_ calls: CallStats) -> Figure {
        guard let median = calls.medianFirstCallContext else {
            return .unknown("not recorded")
        }
        return .known(
            "med \(grouped(Int64(median.rounded())))",
            annotation: runsOver(calls.runsWithFirstCallContext)
        )
    }

    /// `median_peak_context` from the engine. Absent when no run recorded a peak.
    static func medianPeakContext(_ calls: CallStats) -> Figure {
        guard let median = calls.medianPeakContext else {
            return .unknown("not recorded")
        }
        return .known(
            "med \(grouped(Int64(median.rounded())))",
            annotation: runsOver(calls.runsWithPeakContext)
        )
    }

    /// `max_peak_context` from the engine. Absent when no run recorded a peak.
    static func maxPeakContext(_ calls: CallStats) -> Figure {
        guard let peak = calls.maxPeakContext else {
            return .unknown("not recorded")
        }
        return .known("max \(grouped(peak))", annotation: runsOver(calls.runsWithPeakContext))
    }

    /// Compacted runs over runs that recorded a compaction count.
    /// `0/n` is a recorded zero, not unknown.
    static func compactedRuns(_ calls: CallStats) -> Figure {
        guard calls.runsWithCompactionsRecorded > 0 else {
            return .unknown("not recorded")
        }
        return .known("\(calls.runsCompacted)/\(calls.runsWithCompactionsRecorded)")
    }

    /// Peak context for a coordinator row or session summary; `nil` is unknown,
    /// never zero or a partial max.
    static func coordinatorPeakContext(_ context: CoordinatorContextFigures) -> Figure {
        guard let peak = context.peakContextTokens else {
            return .unknown("not recorded")
        }
        return .known("max \(grouped(peak))")
    }

    /// Table cell figure for the Peak ctx column, consulting run fields,
    /// coordinator context summaries, and worker call stats in that order.
    static func peakContextCell(for node: TokenUsageTableNode) -> Figure? {
        if node.kind == .run {
            return recordedCount(node.peakContextTokens)
        }
        if let context = node.coordinatorContext {
            return coordinatorPeakContext(context)
        }
        guard let calls = node.calls else { return nil }
        return maxPeakContext(calls)
    }

    /// Table cell figure for the Compact column, consulting run fields,
    /// coordinator context summaries, and worker call stats in that order.
    static func compactionsCell(for node: TokenUsageTableNode) -> Figure? {
        if node.kind == .run {
            return recordedCount(node.compactions)
        }
        if let context = node.coordinatorContext {
            return recordedCount(context.compactions)
        }
        guard let calls = node.calls else { return nil }
        return compactedRuns(calls)
    }

    /// Table cell figure for the Inbound column (coordinator rows, sessions
    /// and slices only; blank for worker rows).
    static func inboundTurnsCell(for node: TokenUsageTableNode) -> Figure? {
        guard let context = node.coordinatorContext else { return nil }
        return recordedCount(context.inboundTurns)
    }

    /// Inspector label for inbound-message turns vs resolved questions.
    static func inboundTurnsInspectorLabel(usageKind: String) -> String {
        usageKind == TokenUsageTree.bgCoordinatorKind ? "Resolved questions" : "Inbound-message turns"
    }

    /// Compact footer summary of `overall_calls`, omitting absent figures.
    static func overallCallsSummary(_ calls: CallStats) -> String? {
        var parts: [String] = []
        if calls.roundsPerRun != nil {
            parts.append("Rounds: \(roundsPerRun(calls).display)")
        }
        if calls.tokensPerRound != nil {
            parts.append("Tok/round: \(tokensPerRound(calls).display)")
        }
        if calls.medianFirstCallContext != nil {
            parts.append("First ctx: \(medianFirstCallContext(calls).display)")
        }
        if calls.medianPeakContext != nil {
            parts.append("Med peak: \(medianPeakContext(calls).display)")
        }
        if calls.maxPeakContext != nil {
            parts.append("Peak ctx: \(maxPeakContext(calls).display)")
        }
        if calls.runsWithCompactionsRecorded > 0 {
            parts.append("Compact: \(compactedRuns(calls).display)")
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// Canonical launch-record arm set. The app does not parse or rewrite it.
    static func experimentArms(_ recorded: String?) -> String {
        switch recorded {
        case nil: return "not recorded"
        case "{}": return "none running"
        case let text?: return text
        }
    }

    // MARK: - USD

    /// A priced run under half a cent is `<$0.01` so it cannot read as free.
    /// Unpriceable runs hide the figure. Subscription API-equivalent dollars
    /// are named beside the total when the engine reported them separately.
    static func usd(node: TokenUsageTableNode) -> Figure? {
        usd(
            estimated: node.estimatedUsd,
            partial: node.estimatedUsdPartial,
            unpriceableCause: node.unpriceableCause,
            unpricedCauses: node.unpricedCauses,
            unpricedShare: node.unpricedTokenShare,
            subscriptionEstimated: node.measurement?.subscriptionEstimatedUsd
                ?? (node.caveats.contains { $0.code == "subscription_estimate" } ? node.estimatedUsd : nil),
            creditDerived: node.creditDerivedUsd
        )
    }

    static func usd(measurement: CostMeasurement) -> Figure? {
        usd(
            estimated: measurement.estimatedUsd,
            partial: measurement.estimatedUsdPartial,
            unpriceableCause: nil,
            unpricedCauses: measurement.unpricedCauses,
            unpricedShare: measurement.unpricedTokenShare,
            subscriptionEstimated: measurement.subscriptionEstimatedUsd,
            creditDerived: measurement.creditDerivedUsd
        )
    }

    /// Replace `base` with the derived label when the whole dollar figure comes
    /// from credit conversion, otherwise append `(includes derived: ...)`.
    static func applyCreditDerivedLabel(
        base: String,
        estimated: Double,
        creditDerived: [CreditUsdDerivation],
        unit: String = ""
    ) -> String {
        guard !creditDerived.isEmpty else { return base + unit }
        let labels = creditDerived.map(\.label).joined(separator: "; ")
        let derivedUsd = creditDerived.reduce(0.0) { $0 + $1.usd }
        if abs(estimated - derivedUsd) <= 1e-9 {
            return labels + unit
        }
        return base + unit + " (includes derived: \(labels))"
    }

    static func usd(
        estimated: Double?,
        partial: Bool,
        unpriceableCause: String? = nil,
        unpricedCauses: [UnpricedCauseCount] = [],
        unpricedShare: Double? = nil,
        subscriptionEstimated: Double? = nil,
        creditDerived: [CreditUsdDerivation] = [],
        unit: String = ""
    ) -> Figure? {
        if let estimated {
            var text = applyCreditDerivedLabel(
                base: usdAmount(estimated),
                estimated: estimated,
                creditDerived: creditDerived,
                unit: unit
            )
            if let subscriptionEstimated {
                if unit.isEmpty {
                    text += String(
                        format: " (of which $%.2f API-equivalent for subscription drivers)",
                        subscriptionEstimated
                    )
                } else {
                    text += " (includes API-equivalent estimates for subscription drivers)"
                }
            }
            var qualifiers: [String] = []
            if partial {
                text = "≥ " + text
                qualifiers.append(
                    unpricedShare.map { "excl. \(tokenShareText($0)) of tokens" } ?? "some usage not priced"
                )
            }
            let creditBilled = creditBilledUnpricedCauses(unpricedCauses).reduce(0) { $0 + $1.runs }
            if creditBilled > 0 {
                qualifiers.append("excl. \(creditBilled) credit-billed run\(creditBilled == 1 ? "" : "s")")
            }
            if !qualifiers.isEmpty {
                text += " (\(qualifiers.joined(separator: ", ")))"
            }
            return .known(text)
        }
        if partial {
            let share = unpricedShare.map { " (\(tokenShareText($0)) of tokens)" } ?? ""
            return .unknown("not priced\(share)")
        }
        if !unpricedCauses.isEmpty {
            if unpricedCauses.count == 1 && unpricedCauses[0].cause == "subscription_unpriced" {
                return .unknown("unpriced (subscription)")
            }
            return .unknown("unpriced (\(formatUnpricedCauses(unpricedCauses)))")
        }
        if let cause = unpriceableCause {
            switch cause {
            case "subscription_unpriced":
                return .unknown("unpriced (subscription)")
            case "credit_billed_unpriced":
                return .unknown("unpriced (\(unpricedCauseLabel(cause)))")
            default:
                break
            }
        }
        return nil
    }

    /// Plain words for an engine reason code. A code this build does not
    /// know reads as "not priced" rather than showing the raw code.
    static func unpricedCauseLabel(_ cause: String) -> String {
        switch cause {
        case "subscription_unpriced": return "subscription"
        case "credit_billed_unpriced": return "billed in credits"
        case "unknown_model": return "no list price"
        case "model_mixed": return "several models in one run"
        case "model_not_recorded": return "model not recorded"
        case "model_version_not_recorded": return "model version not recorded"
        case "tokens_incomplete": return "incomplete token counts"
        case "capture_unnormalised": return "token counts can't be priced"
        case "driver_unknown": return "driver not recorded"
        case "unmeasured": return "no recorded tokens"
        default: return "not priced"
        }
    }

    /// Floors, so a share short of complete never reads as 100%.
    static func tokenShareText(_ share: Double) -> String {
        if share > 0 && share < 0.001 { return "<0.1%" }
        return String(format: "%.1f%%", (share * 1000 + 1e-9).rounded(.down) / 10)
    }

    /// Compact `reason ×N` list used for USD cells and notes.
    static func formatUnpricedCauses(_ causes: [UnpricedCauseCount]) -> String {
        causes.map { "\(unpricedCauseLabel($0.cause)) ×\($0.runs)" }.joined(separator: ", ")
    }

    /// Causes that belong on a dollar figure's `excl.` qualifier. Subscription
    /// unpriced runs sit beside a priced estimate without renaming it.
    static func creditBilledUnpricedCauses(_ causes: [UnpricedCauseCount]) -> [UnpricedCauseCount] {
        causes.filter { $0.cause == "credit_billed_unpriced" }
    }

    static func usdAmount(_ value: Double) -> String {
        if value > 0 && value < 0.005 {
            return "est. <$0.01"
        }
        return String(format: "est. $%.2f", value)
    }

    // MARK: - Coverage, caveats, labels

    static func unmeasuredReason(caveats: [UsageCaveat]) -> String {
        if caveats.contains(where: { $0.code == "pre_capture" }) {
            return "not instrumented"
        }
        if let unavailable = caveats.first(where: { $0.code == "usage_unavailable" }) {
            return unavailable.detail ?? "not recorded"
        }
        return "not recorded"
    }

    static func noMeasuredReason(_ measurement: CostMeasurement, dominantCaveat: String?) -> String {
        if measurement.runsTotal == 0 {
            return "no runs"
        }
        if let dominantCaveat, !dominantCaveat.isEmpty {
            if dominantCaveat == "usage_unavailable",
               let first = measurement.usageUnavailable.first, !first.isEmpty
            {
                return first
            }
            return caveatLabel(code: dominantCaveat, detail: nil)
        }
        if let first = measurement.usageUnavailable.first, !first.isEmpty {
            return first
        }
        return "not recorded"
    }

    /// Footer coverage summary preserving the distinct counts the engine
    /// already computed: complete, partial, unmeasured, zero (when present),
    /// and priceable (when Estimated USD is enabled).
    static func coverageSummary(_ coverage: UsageCoverage) -> String {
        if coverage.runsTotal == 0 {
            return "0 runs"
        }
        var parts = [
            "\(coverage.runsTotal) runs",
            "\(coverage.runsComplete) complete",
            "\(coverage.runsPartial) partial",
            "\(coverage.runsUnmeasured) unmeasured",
        ]
        if coverage.runsZero > 0 {
            parts.append("\(coverage.runsZero) zero")
        }
        if let priceable = coverage.runsPriceable {
            parts.append("\(priceable) priceable")
        }
        if coverage.runsExcludedCreditBilled > 0 {
            parts.append("\(coverage.runsExcludedCreditBilled) credit-billed")
        }
        return parts.joined(separator: " · ")
    }

    /// Report-level notes shown in the footer. Omits `capture_started` and
    /// `listing_capped` when the window already renders its own banner for
    /// that condition.
    static func footerNotes(for report: TokenUsageRowsReport) -> [UsageNote] {
        report.coverage.notes.filter { note in
            !(report.spansCaptureBoundary && note.code == "capture_started")
                && !(report.truncated && note.code == "listing_capped")
        }
    }

    /// Dominant caveat code from a caveat-count map, prioritizing unmeasured
    /// causes (`pre_capture`, `usage_unavailable`) so an all-unmeasured total
    /// names why its tokens are missing rather than a secondary caveat.
    static func dominantCaveatCode(from counts: [String: Int]) -> String? {
        guard !counts.isEmpty else { return nil }
        let unmeasuredPriority = ["pre_capture", "usage_unavailable"]
        let unmeasuredCounts = counts.filter { unmeasuredPriority.contains($0.key) }
        let pool = unmeasuredCounts.isEmpty ? counts : unmeasuredCounts
        return pool.max { lhs, rhs in
            if lhs.value != rhs.value { return lhs.value < rhs.value }
            let lp = unmeasuredPriority.firstIndex(of: lhs.key) ?? Int.max
            let rp = unmeasuredPriority.firstIndex(of: rhs.key) ?? Int.max
            if lp != rp { return lp > rp }
            return lhs.key > rhs.key
        }?.key
    }

    static func dominantCaveatCode(from caveats: [UsageCaveatCount]) -> String? {
        var counts: [String: Int] = [:]
        for item in caveats where item.runs > 0 {
            counts[item.code, default: 0] += Int(item.runs)
        }
        return dominantCaveatCode(from: counts)
    }

    /// Coverage of an engine-owned measurement. Uses the counts the
    /// engine already computed; does not split complete vs partial
    /// beyond the `tokens_partial` flag the engine set.
    static func coverageBadge(measurement: CostMeasurement, reason: String? = nil) -> String {
        if measurement.runsTotal == 0 {
            return "none"
        }
        let applicable = measurement.tokenApplicableRuns
        if applicable == 0 {
            return "credit-billed"
        }
        if measurement.runsUnmeasured == applicable {
            return reason.map { "none (\($0))" } ?? "none"
        }
        if measurement.tokensPartial {
            return "partial \(measurement.runsMeasured)/\(applicable)"
        }
        if measurement.runsMeasured == applicable {
            return "complete"
        }
        return "partial \(measurement.runsMeasured)/\(applicable)"
    }

    static func coverageBadge(
        complete: UInt32,
        partial: UInt32,
        zero: UInt32,
        unmeasured: UInt32,
        total: UInt32,
        reason: String? = nil
    ) -> String {
        if total == 0 {
            return "none"
        }
        if unmeasured == total {
            return reason.map { "none (\($0))" } ?? "none"
        }
        if partial == 0 && unmeasured == 0 && complete + zero == total {
            return "complete"
        }
        let measured = complete + partial + zero
        return "partial \(measured)/\(total)"
    }

    static func runCoverageBadge(_ coverage: RunCoverage, reason: String? = nil, creditBilled: Bool = false) -> String {
        if creditBilled {
            return "credit-billed"
        }
        switch coverage {
        case .measured, .zero: return "complete"
        case .partial: return "partial"
        case .unmeasured: return reason.map { "none (\($0))" } ?? "none"
        }
    }

    static func runsRatio(
        measured: UInt32,
        total: UInt32,
        outsideWindow: UInt32 = 0,
        creditBilled: UInt32 = 0
    ) -> String {
        var text = "\(measured)/\(total)"
        if creditBilled > 0 {
            text += " (\(creditBilled) credit-billed)"
        }
        if outsideWindow > 0 {
            text += " (+\(outsideWindow) outside)"
        }
        return text
    }

    /// Footer sentence summarizing overlapping live implementation executions,
    /// when any run in the report carries the `overlapping_execution` caveat.
    static func overlappingExecutionFooterSentence(for coverage: UsageCoverage) -> String? {
        guard let count = coverage.byCaveat.first(where: { $0.code == "overlapping_execution" })?.runs,
              count > 0
        else {
            return nil
        }
        if count == 1 {
            return "1 run belonged to an implementation execution whose active interval overlapped another live implementation execution on the same work item."
        }
        return "\(count) runs belonged to implementation executions whose active intervals overlapped another live implementation execution on the same work item."
    }

    /// Deduplicate caveats by code (preserving first detail per code, sorted by
    /// code) and format them as readable sentences for the Caveats column tooltip.
    static func uniqueCaveats(_ caveats: [UsageCaveat]) -> [UsageCaveat] {
        var byCode: [String: UsageCaveat] = [:]
        for caveat in caveats {
            if let existing = byCode[caveat.code] {
                if (existing.detail == nil || existing.detail?.isEmpty == true),
                   let detail = caveat.detail, !detail.isEmpty
                {
                    byCode[caveat.code] = caveat
                }
            } else {
                byCode[caveat.code] = caveat
            }
        }
        return byCode.keys.sorted().compactMap { byCode[$0] }
    }

    static func caveatColumnTooltip(for caveats: [UsageCaveat]) -> String {
        uniqueCaveats(caveats).map(caveatSentence).joined(separator: "\n")
    }

    static func caveatLabel(code: String, detail: String?) -> String {
        switch code {
        case "pre_capture": return "not instrumented"
        case "driver_not_recorded": return "driver not recorded"
        case "gross_input": return "gross input"
        case "subagents_excluded": return "subagents excluded"
        case "synthetic_model": return "<synthetic>"
        case "model_from_launch_tuple": return "model from launch"
        case "model_mixed": return "mixed models"
        case "tokens_partial": return detail.map { "partial (\($0))" } ?? "partial classes"
        case "usage_unavailable": return detail ?? "not recorded"
        case "unpriced_model": return "unpriced model"
        case "estimate_only": return "estimate"
        case "unsplit_cache_write": return "unsplit cache write"
        case "subscription_estimate": return "API-equivalent (subscription)"
        case "metered_usage": return "metered tokens"
        case "context_price_tier": return detail ?? "context price tier"
        case "model_price_proxy": return detail ?? "model price proxy"
        case "unreported_cache_write": return detail ?? "cache writes not reported"
        case "overlapping_execution": return detail.map { "overlapped \($0)" } ?? "overlapping execution"
        default: return detail.map { "\(code): \($0)" } ?? code
        }
    }

    static func caveatSentence(_ caveat: UsageCaveat) -> String {
        switch caveat.code {
        case "pre_capture":
            return "This run started before per-run token capture, so its tokens were not recorded."
        case "driver_not_recorded":
            return "No driver was recorded for this execution."
        case "gross_input":
            return "This driver's input already includes cache reads, so its total is not comparable with net-input drivers."
        case "subagents_excluded":
            return "Claude subagent tokens are not included in this figure."
        case "synthetic_model":
            return "The observed model is the literal <synthetic> marker."
        case "model_from_launch_tuple":
            return "No model was observed; the launched alias is shown instead."
        case "model_mixed":
            return "More than one model was observed in this run, so it is not priced at a single model's rate."
        case "tokens_partial":
            if let detail = caveat.detail, !detail.isEmpty {
                return "Some token classes were not reported (\(detail)); known classes are a floor."
            }
            return "Some token classes were not reported; known classes are a floor."
        case "usage_unavailable":
            return caveat.detail ?? "Usage was not recorded."
        case "unpriced_model":
            return "No complete price exists for this model in the estimate table."
        case "estimate_only":
            return "USD is an estimate against a sourced rate table, not billing truth."
        case "unsplit_cache_write":
            return "Cache-write tokens were priced at the short-retention cache-write rate (Claude 5m / OpenAI 30m) because no 5m/1h split or 1h rate was available."
        case "subscription_estimate":
            return caveat.detail ?? "USD is an API-equivalent estimate for a subscription driver, not a billed invoice."
        case "metered_usage":
            return caveat.detail ?? "USD estimates metered token usage at provider list rates."
        case "context_price_tier":
            return caveat.detail ?? "The long-context price tier was selected from the recorded prompt size."
        case "model_price_proxy":
            return caveat.detail ?? "This model used a labelled list-price proxy."
        case "unreported_cache_write":
            return caveat.detail ?? "Cache writes were not reported by the provider."
        case "overlapping_execution":
            if let detail = caveat.detail, !detail.isEmpty {
                return "This implementation execution overlapped another live implementation execution on the same work item (\(detail))."
            }
            return "This implementation execution overlapped another live implementation execution on the same work item."
        default:
            if let detail = caveat.detail, !detail.isEmpty {
                return "\(caveat.code): \(detail)"
            }
            return caveat.code
        }
    }

    static func driverLabel(_ slug: String?, source: DriverSource? = nil) -> String {
        let name: String
        if slug == "kiro" {
            name = "Kiro"
        } else if let slug, !slug.isEmpty {
            name = DriverSlug(rawValue: slug)?.displayName ?? slug
        } else {
            name = "not recorded"
        }
        if source == .resolved {
            return "\(name) (current routing)"
        }
        return name
    }

    /// Driver-group heading when the engine's label is the slug itself
    /// (`agy-3p`) or missing. A distinct engine label wins so a future
    /// rename on the wire still shows through.
    static func driverGroupLabel(value: String, engineLabel: String?) -> String {
        if let engineLabel, !engineLabel.isEmpty, engineLabel != value {
            return engineLabel
        }
        if value == "(none)" {
            return "not recorded"
        }
        return driverLabel(value)
    }

    static func harnessLabel(_ harness: String?) -> String {
        switch harness {
        case "claude": return "Claude Code"
        case "codex": return "Codex"
        case "grok": return "Grok"
        case "agy": return "Antigravity"
        case "kiro": return "Kiro"
        case "opencode": return "OpenCode"
        case "(none)": return "not recorded"
        case let value?: return value.isEmpty ? "not recorded" : value
        case nil: return "not recorded"
        }
    }

    static func modelVendorLabel(_ vendor: String?) -> String {
        switch vendor {
        case "anthropic": return "Anthropic"
        case "openai": return "OpenAI"
        case "google": return "Google"
        case "xai": return "xAI"
        case "deepseek": return "DeepSeek"
        case "amazon": return "Amazon"
        case "moonshot": return "Moonshot AI"
        case "zhipu": return "Zhipu AI"
        case "alibaba": return "Alibaba"
        case "meta": return "Meta"
        case "mistral": return "Mistral AI"
        case "mixed": return "Mixed models"
        case "other": return "Other"
        case "(none)": return "no model recorded"
        case let value?: return value.isEmpty ? "not recorded" : value
        case nil: return "not recorded"
        }
    }

    /// Harness-group heading. A distinct engine label wins so a future
    /// rename on the wire still shows through.
    static func harnessGroupLabel(value: String, engineLabel: String?) -> String {
        if let engineLabel, !engineLabel.isEmpty, engineLabel != value {
            return engineLabel
        }
        if value == "(none)" {
            return "not recorded"
        }
        return harnessLabel(value)
    }

    /// Model-vendor-group heading. A distinct engine label wins so a future
    /// rename on the wire still shows through.
    static func modelVendorGroupLabel(value: String, engineLabel: String?) -> String {
        if let engineLabel, !engineLabel.isEmpty, engineLabel != value {
            return engineLabel
        }
        if value == "(none)" {
            return "no model recorded"
        }
        return modelVendorLabel(value)
    }

    static func duration(ms: Int64?) -> String {
        guard let ms else { return "—" }
        return unsignedDurationSeconds(UInt64(max(0, ms / 1000)), includeDays: false)
    }

    static func unsignedDurationSeconds(_ secs: UInt64, includeDays: Bool = true) -> String {
        if secs < 60 {
            return "\(secs)s"
        } else if secs < 3_600 {
            let m = secs / 60
            let s = secs % 60
            return s == 0 ? "\(m)m" : "\(m)m \(s)s"
        } else if secs < 86_400 || !includeDays {
            let h = secs / 3_600
            let m = (secs % 3_600) / 60
            return m == 0 ? "\(h)h" : "\(h)h \(m)m"
        } else {
            let d = secs / 86_400
            let h = (secs % 86_400) / 3_600
            return h == 0 ? "\(d)d" : "\(d)d \(h)h"
        }
    }


    static func grouped(_ value: Int64) -> String {
        let formatter = NumberFormatter()
        formatter.numberStyle = .decimal
        formatter.groupingSeparator = ","
        formatter.usesGroupingSeparator = true
        formatter.maximumFractionDigits = 0
        return formatter.string(from: NSNumber(value: value)) ?? "\(value)"
    }

    /// A peak prompt size: a token count, or `Unknown` when not every call's
    /// size was recorded (the unseen call could be the largest). Never zero.
    static func peakContext(_ value: Int64?) -> String {
        value.map { "\(grouped($0)) tokens" } ?? "Unknown"
    }

    /// A compaction or inbound-turn count; `Not recorded` is never shown as zero.
    static func contextCount(_ value: Int64?) -> String {
        value.map { grouped($0) } ?? "Not recorded"
    }

    /// The coordinator experiment arms in force, as the `experiment_arm`
    /// dimension encodes them.
    static func coordinatorArms(_ encoded: String?) -> String {
        switch encoded {
        case nil: return "Not recorded"
        case "{}": return "No coordinator experiments"
        case let arms?: return arms
        }
    }

    /// One line per local calendar day of a coordinator session's context shape.
    static func coordinatorDayLine(
        _ day: CoordinatorDayUsage,
        usageKind: String = TokenUsageTree.coordinatorKind,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        let dayText = FriendlyDate.dateOnly(
            Date(timeIntervalSince1970: TimeInterval(day.dayStartEpochS)),
            now: now,
            calendar: calendar
        )
        let inbound = usageKind == TokenUsageTree.bgCoordinatorKind ? "resolved questions" : "inbound turns"
        return "\(dayText) · peak \(peakContext(day.peakContextTokens)) · "
            + "compactions \(contextCount(day.compactions)) · \(inbound) \(contextCount(day.inboundTurns))"
    }

    /// Format an epoch second as a friendly local date (omitting the current year).
    static func localDateString(
        epochS: Int64,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        FriendlyDate.dateOnly(
            Date(timeIntervalSince1970: TimeInterval(epochS)),
            now: now,
            calendar: calendar
        )
    }

    /// Format an epoch second as a friendly local date and time.
    static func localTimestampString(
        epochS: Int64,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        FriendlyDate.format(
            Date(timeIntervalSince1970: TimeInterval(epochS)),
            now: now,
            calendar: calendar
        )
    }

    private static func append(_ existing: String?, _ extra: String) -> String {
        if let existing, !existing.isEmpty {
            return "\(existing) \(extra)"
        }
        return extra
    }

    private static func runsOver(_ count: UInt32) -> String {
        count == 1 ? "1 run" : "\(count) runs"
    }

    // MARK: - Provider credits

    /// Format a credit quantity without truncating small sub-cent credits to
    /// zero or emitting trailing decimal noise. Matches `boss cost`.
    static func creditAmount(_ value: Double) -> String {
        guard value.isFinite else { return "unknown" }
        if value == 0 { return "0" }
        let formatted = String(format: "%.6f", value)
        var trimmed = formatted
        while trimmed.last == "0" {
            trimmed.removeLast()
        }
        if trimmed.last == "." {
            trimmed.removeLast()
        }
        if trimmed.isEmpty || trimmed == "-0" {
            return "0"
        }
        return trimmed
    }

    static func creditPortion(_ label: String, amount: Double?, runsWith: UInt32, runsTotal: UInt32) -> String {
        switch amount {
        case let value? where runsWith > 0 && runsWith < runsTotal:
            return "\(label)=\(creditAmount(value)) (partial \(runsWith)/\(runsTotal) runs)"
        case let value?:
            return "\(label)=\(creditAmount(value))"
        case nil:
            return "\(label)=unknown"
        }
    }

    /// One summary line for one credit unit across a set of runs.
    static func creditTotalsLine(_ totals: ProviderCreditTotals) -> String {
        let runWord = totals.runsWithCredits == 1 ? "run" : "runs"
        return "\(totals.unit) (\(totals.runsWithCredits) \(runWord)): "
            + "\(creditPortion("main", amount: totals.main, runsWith: totals.runsWithMain, runsTotal: totals.runsWithCredits)), "
            + "\(creditPortion("auxiliary", amount: totals.auxiliary, runsWith: totals.runsWithAuxiliary, runsTotal: totals.runsWithCredits)), "
            + "\(creditPortion("delegated", amount: totals.delegated, runsWith: totals.runsWithDelegated, runsTotal: totals.runsWithCredits))"
    }

    /// Compact cell for a Credits column on a measurement. Never combines
    /// distinct units or blends auxiliary/delegated into main.
    static func measurementCreditsCell(_ measurement: CostMeasurement) -> String {
        if measurement.providerCredits.isEmpty {
            return measurement.runsExcludedCreditBilled > 0 ? "unknown" : "—"
        }
        return measurement.providerCredits.map(totalsCompact).joined(separator: "; ")
    }

    /// Compact cell for one run's provider credits.
    static func runCreditsCell(_ credits: RunProviderCredits?, creditBilled: Bool) -> String {
        guard let credits else {
            return creditBilled ? "unknown" : "—"
        }
        let main = credits.main.map(creditAmount) ?? "main=unknown"
        var extras: [String] = []
        if let aux = credits.auxiliary {
            extras.append("aux \(creditAmount(aux))")
        }
        if let del = credits.delegated {
            extras.append("del \(creditAmount(del))")
        }
        if let basis = credits.basis, !basis.isEmpty {
            extras.append(basis)
        }
        if extras.isEmpty {
            return "\(main) \(credits.unit)"
        }
        return "\(main) \(credits.unit) (\(extras.joined(separator: ", ")))"
    }

    static func creditsCell(for node: TokenUsageTableNode) -> String {
        if let credits = node.runProviderCredits {
            return runCreditsCell(credits, creditBilled: node.creditBilled)
        }
        if let measurement = node.measurement {
            return measurementCreditsCell(measurement)
        }
        if node.creditBilled {
            return "unknown"
        }
        return "—"
    }

    static func creditTotalsSummary(_ totals: [ProviderCreditTotals]) -> [String] {
        totals.map { "Credits: \(creditTotalsLine($0))" }
    }

    private static func totalsCompact(_ totals: ProviderCreditTotals) -> String {
        let main: String
        if let value = totals.main {
            if totals.mainPartial {
                main = "\(creditAmount(value)) (partial \(totals.runsWithMain)/\(totals.runsWithCredits))"
            } else {
                main = creditAmount(value)
            }
        } else {
            main = "main=unknown"
        }
        var extras: [String] = []
        if let aux = totals.auxiliary {
            let suffix = totals.auxiliaryPartial
                ? " (\(totals.runsWithAuxiliary)/\(totals.runsWithCredits))"
                : ""
            extras.append("aux \(creditAmount(aux))\(suffix)")
        }
        if let del = totals.delegated {
            let suffix = totals.delegatedPartial
                ? " (\(totals.runsWithDelegated)/\(totals.runsWithCredits))"
                : ""
            extras.append("del \(creditAmount(del))\(suffix)")
        }
        if extras.isEmpty {
            return "\(main) \(totals.unit)"
        }
        return "\(main) \(totals.unit) (\(extras.joined(separator: ", ")))"
    }
}
