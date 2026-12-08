import Foundation

/// Display strings for the Top runs tab and the work-item cost section. As in
/// the rest of `TokenUsageFormatter`, every figure is the engine's; the only
/// work here is picking a field, grouping digits and labelling what is unknown
/// or estimated.
extension TokenUsageFormatter {
    /// Name the engine gives a run whose execution has no task.
    static let noTaskName = "(no task)"

    // MARK: - Top runs

    /// `T<short id> <name>` for a task; `(no task) · <work item id>` for a
    /// run not bound to one.
    static func workItemLabel(shortId: Int64?, workItemId: String, name: String) -> String {
        if let shortId {
            return "T\(shortId) \(name)"
        }
        if name == noTaskName {
            return "\(noTaskName) · \(workItemId)"
        }
        return name
    }

    /// A ranked run is measured, so its total is a real number. When a class
    /// was not recorded the total counts only the known classes and is a floor.
    /// Unmeasured and in-flight runs have no total: unknown, never zero.
    static func topRunTotal(_ row: CostTopRow) -> Figure {
        if row.inFlight {
            return .unknown("in flight")
        }
        if row.unmeasured {
            return .unknown("unmeasured")
        }
        guard let total = row.totalTokens else {
            return .unknown("unmeasured")
        }
        return .known(grouped(total), annotation: row.tokensPartial ? "floor" : nil)
    }

    /// One class of a ranked run. A class the provider did not report is
    /// unknown in that cell, never a displayed zero.
    static func topRunClass(_ value: Int64?) -> Figure {
        guard let value else { return .unknown("unknown") }
        return .known(grouped(value))
    }

    static func topRunDriver(_ row: CostTopRow) -> String {
        driverLabel(row.driver)
    }

    /// Shown only when the window asks for an estimate. A run the engine could
    /// not price reads as unknown, never as `$0.00`.
    static func topRunUsd(_ row: CostTopRow, requested: Bool) -> Figure? {
        guard requested else { return nil }
        guard let estimated = row.estimatedUsd else {
            return .unknown("no estimate")
        }
        var figure = Figure.known(usdAmount(estimated))
        if row.unsplitCacheWrite {
            figure.annotation = "unsplit cache write"
        }
        return figure
    }

    /// The caveats the top-runs reply carries. USD-only codes stay hidden
    /// when the estimate toggle is off. An older engine that omitted `caveats`
    /// still surfaces partial classes and unsplit cache-write from the flags.
    static func topRunCaveats(_ row: CostTopRow, estimateRequested: Bool) -> [UsageCaveat] {
        let source: [UsageCaveat]
        if row.caveats.isEmpty {
            var fallback: [UsageCaveat] = []
            if row.tokensPartial {
                fallback.append(UsageCaveat(code: "tokens_partial", detail: nil))
            }
            if estimateRequested, row.unsplitCacheWrite {
                fallback.append(UsageCaveat(code: "unsplit_cache_write", detail: nil))
            }
            source = fallback
        } else {
            source = row.caveats
        }
        return source.filter { caveat in
            switch caveat.code {
            case "unsplit_cache_write", "estimate_only":
                return estimateRequested
            default:
                return true
            }
        }
    }

    /// SF Symbol for a caveat code; unknown codes get a generic icon so an
    /// engine ahead of the app still shows something.
    static func caveatSymbol(_ code: String) -> String {
        switch code {
        case "pre_capture": return "clock"
        case "gross_input": return "arrow.left.arrow.right"
        case "synthetic_model": return "exclamationmark.triangle.fill"
        case "tokens_partial": return "circle.lefthalf.filled"
        case "usage_unavailable": return "questionmark.circle"
        case "subagents_excluded": return "person.2.slash"
        case "estimate_only": return "dollarsign.circle"
        case "unsplit_cache_write": return "dollarsign.circle"
        case "overlapping_execution": return "square.on.square"
        case "unmeasured": return "questionmark.circle"
        case "in_flight": return "airplane"
        default: return "info.circle"
        }
    }

    /// Notes under the ranking: what the ranking leaves out and why. Every one
    /// says "unknown" or "not ranked"; nothing is scored as zero.
    static func topRunsNotes(_ report: TopCostReport, estimateRequested: Bool) -> [String] {
        var notes: [String] = []
        let unmeasured = report.rows.filter(\.unmeasured).count
        if unmeasured > 0 {
            let sentence = unmeasured == 1
                ? "1 unmeasured run is listed after the ranking, newest start first (not scored as zero). Limit applies only to measured rows."
                : "\(unmeasured) unmeasured runs are listed after the ranking, newest start first (not scored as zero). Limit applies only to measured rows."
            notes.append(sentence)
        }
        for coordinator in report.unmeasuredCoordinator {
            var sentence = "\(coordinator.label) (\(coordinator.status)): usage unknown, not ranked"
            if let reason = coordinator.reason, !reason.isEmpty {
                sentence += " — \(reason)"
            }
            notes.append(sentence)
        }
        if report.excludedCreditBilledCount > 0 {
            let sentence = report.excludedCreditBilledCount == 1
                ? "1 credit-billed run in this range is left out of token ranking (not scored as zero tokens)."
                : "\(report.excludedCreditBilledCount) credit-billed runs in this range are left out of token ranking (not scored as zero tokens)."
            notes.append(sentence)
        }
        if report.truncated {
            notes.append("Showing the top \(report.limit) runs; more measured runs exist in this range.")
        }
        if estimateRequested, !report.pricingGaps.isEmpty {
            notes.append("USD estimate leaves out runs on: \(report.pricingGaps.joined(separator: ", ")) (no complete price).")
        }
        return notes
    }

    static func topCreditRunsHeadline(_ report: TopCostReport) -> String? {
        guard !report.creditRows.isEmpty || !report.creditTotals.isEmpty else { return nil }
        let runs = report.creditRows.count == 1 ? "1 run" : "\(report.creditRows.count) runs"
        return "Top credit-billed \(runs) (separate from token ranking)"
    }

    static func topCreditRunUsd(_ row: CostCreditTopRow, requested: Bool) -> Figure? {
        guard requested else { return nil }
        return usd(
            estimated: nil,
            partial: false,
            unpriceableCause: row.unpriceableCause
        ) ?? .unknown("no estimate")
    }

    static func topCreditRunsTruncationNote(_ report: TopCostReport) -> String? {
        guard report.creditRowsTruncated else { return nil }
        return "Showing the top \(report.limit) credit-billed runs; more exist in this range."
    }

    static func topRunsHeadline(_ report: TopCostReport) -> String {
        let measured = report.rows.filter { !$0.unmeasured }.count
        let runs = measured == 1 ? "1 run" : "\(measured) runs"
        return "Top \(runs) by total tokens · \(rangeSentence(sinceEpochS: report.sinceEpochS, untilEpochS: report.untilEpochS))"
    }

    /// Gross-input runs mixed with net-input runs are not like for like when
    /// ranked by total. Same rule as `TokenUsageTree.mixesInputConventions`:
    /// unknown conventions are ignored, never treated as a second convention.
    static func topRunsMixedConventionNote(_ report: TopCostReport) -> String? {
        var seen = Set<InputConvention>()
        for row in report.rows {
            if row.inputConvention != .unknown {
                seen.insert(row.inputConvention)
            }
        }
        guard seen.contains(.gross), seen.contains(.net) else { return nil }
        return "Codex input already includes cache reads, so ranking by Total is not comparable across drivers."
    }

    /// Range line for the Top runs header, in UTC like the other window dates.
    static func rangeSentence(sinceEpochS: Int64, untilEpochS: Int64) -> String {
        "\(utcDateString(epochS: sinceEpochS)) to \(utcDateString(epochS: untilEpochS)) UTC"
    }

    static let maxExecutionRows = 5

    // MARK: - Work item cost

    struct ClassFigure: Equatable, Sendable {
        var title: String
        var figure: Figure
    }

    struct ExecutionFigure: Equatable, Sendable, Identifiable {
        var id: String
        var kind: String
        var status: String
        var models: String
        var total: Figure
        var runs: String
    }

    /// Everything the work-item cost section renders, so the view stays layout.
    struct WorkItemCostSummary: Equatable, Sendable {
        var total: Figure
        var compactTotal: String { total.isUnknown ? "not recorded" : total.display }
        var classes: [ClassFigure]
        var runs: String
        var compactRuns: String
        var remainingExecutions: Int
        var runsDetail: String?
        var revisions: String
        var activeTime: String
        /// Present only when the estimate toggle is on.
        var usd: Figure?
        var usdNote: String?
        var executions: [ExecutionFigure]
        var notes: [String]
    }

    static func workItemCostSummary(_ report: TaskCostReport, estimateUsd: Bool) -> WorkItemCostSummary {
        let overall = report.overall
        let total = measurementTotal(overall, containsGross: overall.containsGross, dominantCaveat: nil)
        let classes = [
            ClassFigure(title: "Input", figure: measurementClass(overall.inputTokens, measurement: overall)),
            ClassFigure(title: "Output", figure: measurementClass(overall.outputTokens, measurement: overall)),
            ClassFigure(title: "Cache write", figure: measurementClass(overall.cacheCreationTokens, measurement: overall)),
            ClassFigure(title: "Cache read", figure: measurementClass(overall.cacheReadTokens, measurement: overall)),
        ]

        var runsDetail: [String] = []
        if overall.runsUnmeasured > 0 {
            runsDetail.append("\(overall.runsUnmeasured) with no recorded tokens (unknown, not zero)")
        }
        if overall.runsZero > 0 {
            runsDetail.append("\(overall.runsZero) recorded zero")
        }
        if overall.runsExcludedCreditBilled > 0 {
            runsDetail.append("\(overall.runsExcludedCreditBilled) credit-billed (left out of token totals)")
        }

        var usd: Figure?
        var usdNote: String?
        if estimateUsd {
            usd = TokenUsageFormatter.usd(
                estimated: overall.estimatedUsd,
                partial: overall.estimatedUsdPartial,
                unpriceableCause: nil,
                unpricedCauses: creditBilledUnpricedCauses(overall.unpricedCauses),
                subscriptionEstimated: overall.subscriptionEstimatedUsd
            ) ?? .unknown("no estimate")
            usdNote = "Estimate from a rate table, not billing."
        }

        var notes: [String] = []
        if overall.tokensPartial {
            notes.append("Some token classes were not recorded on some runs, so these totals are a floor.")
        }
        if estimateUsd, !report.pricingGaps.isEmpty {
            notes.append("USD estimate leaves out models with no complete price: \(report.pricingGaps.joined(separator: ", ")).")
        }
        if !overall.providerCredits.isEmpty {
            notes.append(contentsOf: creditTotalsSummary(overall.providerCredits))
        } else if overall.runsExcludedCreditBilled > 0 {
            notes.append("Provider credits unknown — none of the \(overall.runsExcludedCreditBilled) credit-billed run(s) recorded credit data.")
        }
        if let reason = overall.usageUnavailable.first(where: { !$0.isEmpty }), overall.runsMeasured == 0 {
            notes.append(reason)
        }

        let ranked = report.byExecution.sorted { lhs, rhs in
            if lhs.measurement.totalTokens != rhs.measurement.totalTokens {
                return lhs.measurement.totalTokens > rhs.measurement.totalTokens
            }
            return lhs.executionId < rhs.executionId
        }
        let executions = ranked.prefix(maxExecutionRows).map { row in
            ExecutionFigure(
                id: row.executionId,
                kind: row.kind,
                status: row.status,
                models: row.models.isEmpty ? "model not recorded" : row.models.joined(separator: ", "),
                total: measurementTotal(
                    row.measurement,
                    containsGross: row.measurement.containsGross,
                    dominantCaveat: nil
                ),
                runs: runsRatio(
                    measured: row.measurement.runsMeasured,
                    total: row.measurement.runsTotal,
                    creditBilled: row.measurement.runsExcludedCreditBilled
                )
            )
        }

        return WorkItemCostSummary(
            total: total,
            classes: classes,
            runs: "\(overall.runsMeasured) of \(overall.runsTotal) runs measured",
            compactRuns: "\(overall.runsMeasured)/\(overall.runsTotal) runs",
            remainingExecutions: max(0, report.byExecution.count - executions.count),
            runsDetail: runsDetail.isEmpty ? nil : runsDetail.joined(separator: " · "),
            revisions: revisionsSentence(report.revisionsIncluded),
            activeTime: TokenUsageFormatter.activeTime(ms: overall.agentActiveMs, measuredRuns: overall.runsWithActiveTime, totalRuns: overall.runsTotal),
            usd: usd,
            usdNote: usdNote,
            executions: executions,
            notes: notes
        )
    }

    static func revisionsSentence(_ included: UInt32) -> String {
        switch included {
        case 0: return "No revisions"
        case 1: return "Includes 1 revision"
        default: return "Includes \(included) revisions"
        }
    }
}

extension TokenUsageTree {
    /// The run row with `runId` anywhere in the current breakdown, if the
    /// breakdown contains it (a filter, grouping or the run cap can leave it out).
    static func runNode(runId: String, in nodes: [TokenUsageTableNode]) -> TokenUsageTableNode? {
        firstNode(in: nodes) { $0.kind == .run && $0.id.hasSuffix("/run:\(runId)") }
    }

    /// The task or revision row for a work item, preferring the task row over a
    /// revision row when both exist.
    static func workItemNode(workItemId: String, in nodes: [TokenUsageTableNode]) -> TokenUsageTableNode? {
        firstNode(in: nodes) { ($0.kind == .task || $0.kind == .revision) && $0.taskId == workItemId }
    }
}
