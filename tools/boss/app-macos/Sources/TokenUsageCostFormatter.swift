import Foundation

/// Display strings for the Top runs tab and the work-item cost section. As in
/// the rest of `TokenUsageFormatter`, every figure is the engine's; the only
/// work here is picking a field, grouping digits and labelling what is unknown
/// or estimated.
extension TokenUsageFormatter {
    static func isErgoModel(_ model: String) -> Bool {
        ["global.amazon.ergo-1.0", "us.amazon.ergo-1.0"].contains(model)
    }

    static func cacheWriteTitle(models: [String]) -> String {
        !models.isEmpty && models.allSatisfy(isErgoModel) ? "Cache write (30m)" : "Cache write"
    }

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
    static func topRunTotal(_ row: CostTopRow) -> Figure {
        .known(grouped(row.totalTokens), annotation: row.tokensPartial ? "floor" : nil)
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
            case "unsplit_cache_write", "estimate_only", "metered_usage":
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
        default: return "info.circle"
        }
    }

    /// Notes under the ranking: what the ranking leaves out and why. Every one
    /// says "unknown" or "not ranked"; nothing is scored as zero.
    static func topRunsNotes(_ report: TopCostReport, estimateRequested: Bool) -> [String] {
        var notes: [String] = []
        if report.excludedUnmeasuredCount > 0 {
            let sentence = report.excludedUnmeasuredCount == 1
                ? "1 run in this range has no recorded tokens, so it is not ranked and is not counted as zero."
                : "\(report.excludedUnmeasuredCount) runs in this range have no recorded tokens, so they are not ranked and are not counted as zero."
            let kinds = report.excludedUnmeasuredByKind
                .map { "\($0.count) × \($0.kind)" }
                .joined(separator: ", ")
            notes.append(kinds.isEmpty ? sentence : "\(sentence) (\(kinds))")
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
        // The per-model notice says this in more detail when it can.
        if estimateRequested, !report.pricingGaps.isEmpty,
           TokenUsageUnpricedNotice.lines(report.driverCoverage).isEmpty {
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
        if let derived = row.creditDerivedUsd {
            return .known(derived.label)
        }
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

    static func topRunsHeadline(
        _ report: TopCostReport,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        let runs = report.rows.count == 1 ? "1 run" : "\(report.rows.count) runs"
        return "Top \(runs) by total tokens · \(rangeSentence(sinceEpochS: report.sinceEpochS, untilEpochS: report.untilEpochS, now: now, calendar: calendar))"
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

    /// Range line for the Top runs header, in friendly local dates.
    static func rangeSentence(
        sinceEpochS: Int64,
        untilEpochS: Int64,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        "\(localDateString(epochS: sinceEpochS, now: now, calendar: calendar)) to \(localDateString(epochS: untilEpochS, now: now, calendar: calendar))"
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
        let models = report.byExecution.flatMap(\.models)
        let hasErgo = models.contains(where: isErgoModel)
        let onlyErgo = !models.isEmpty && models.allSatisfy(isErgoModel)
        let total = measurementTotal(overall, containsGross: overall.containsGross, dominantCaveat: nil)
        let classes = [
            ClassFigure(title: "Input", figure: measurementClass(overall.inputTokens, measurement: overall)),
            ClassFigure(title: "Output", figure: measurementClass(overall.outputTokens, measurement: overall)),
            ClassFigure(title: cacheWriteTitle(models: models), figure: measurementClass(overall.cacheCreationTokens, measurement: overall)),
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
                unpricedShare: overall.unpricedTokenShare,
                subscriptionEstimated: overall.subscriptionEstimatedUsd,
                creditDerived: overall.creditDerivedUsd
            ) ?? .unknown("no estimate")
            usdNote = onlyErgo
                ? "Metered Bedrock estimate from token list rates, not billing."
                : "Estimate from a rate table, not billing."
        }

        var notes: [String] = []
        if hasErgo {
            notes.append("Ergo cache writes use 30-minute retention; cache reads are priced separately.")
        }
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
        if !overall.creditDerivedUsd.isEmpty {
            notes.append("Kiro credits are valued at a configured per-credit rate as a derived view, not billing truth or token list pricing.")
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
