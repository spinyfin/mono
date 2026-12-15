import SwiftUI

struct ReviewScopeView: View {
    var report: ReviewScopeStatsReport?
    var product: String?
    var reveal: (String, String) -> Void
    @State private var trigger: String?
    @State private var answer: String?
    @State var showingFindings = false

    var body: some View {
        if let report {
            let selected = report.products.first { $0.productId == product }
            let stats = selected.map { $0.bucket } ?? report.totals
            if product != nil && selected == nil {
                Text("No scope decisions for this product in the selected window.").foregroundStyle(.secondary)
            } else {
            VStack(alignment: .leading, spacing: 12) {
                Text("Scope decisions").font(.headline)
                Text("All experiments. Decisions raised in the selected window; answers reflect the latest recorded outcome. Rates are shares of held findings; triggers can overlap.")
                    .font(.caption).foregroundStyle(.secondary)
                if report.rows.isEmpty { Text("No scope decisions in this window.").foregroundStyle(.secondary) }
                ReviewDataTable(data: ReviewMetricTable(headers: ["Decisions", "Held findings", "Median time to answer"], rows: [
                    [String(stats.decisionsRaised), String(stats.findingsHeld), TokenUsageReviewFormatter.duration(stats.medianTimeToAnswerSecs)],
                ]))
                ReviewDataTable(data: ReviewMetricTable(headers: ["Answer", "Findings", "Share of held findings"], rows: answerCells(stats.byAnswer).map {
                    [TokenUsageReviewFormatter.label($0.0), String($0.1), TokenUsageReviewFormatter.rate(stats.answerRates[$0.0] ?? nil)]
                }))
                ReviewDataTable(data: ReviewMetricTable(headers: ["Trigger", "Findings", "Share of held", "In scope", "Dropped", "Follow-up", "Unanswered"], rows: triggerCells(stats.byTrigger).map { key, count in
                    let answers = stats.byTriggerAnswer[key]
                    return [key.uppercased(), String(count), TokenUsageReviewFormatter.rate(stats.triggerRates[key] ?? nil),
                            answers.map { String($0.inScope) } ?? "Unknown", answers.map { String($0.dropped) } ?? "Unknown",
                            answers.map { String($0.followUp) } ?? "Unknown", answers.map { String($0.unanswered) } ?? "Unknown"]
                }))
                Text("A: change existing stored data · B: new persisted surface or integration · C: unverified real-world premise · D: large fix")
                    .font(.caption).foregroundStyle(.secondary)
                DisclosureGroup("Individual held findings", isExpanded: $showingFindings) {
                    HStack {
                        Picker("Trigger", selection: $trigger) {
                            Text("All triggers").tag(String?.none)
                            ForEach(["A", "B", "C", "D"], id: \.self) { Text($0).tag(Optional($0)) }
                        }
                        Picker("Answer", selection: $answer) {
                            Text("All answers").tag(String?.none)
                            ForEach(["in_scope", "dropped", "follow_up", "unanswered"], id: \.self) {
                                Text(TokenUsageReviewFormatter.label($0)).tag(Optional($0))
                            }
                        }
                    }
                    ForEach(report.rows.filter(matches), id: \.id) { row in
                        VStack(alignment: .leading, spacing: 6) {
                            Text("\(row.findingId): \(row.findingTitle)").font(.headline)
                            Text("\(row.scopeReason) · \(TokenUsageReviewFormatter.label(row.answer)) · Time to answer: \(TokenUsageReviewFormatter.duration(row.timeToAnswerSecs))")
                            ReviewFindingLinks(name: row.workItemName, pr: row.prUrl) { reveal(row.workItemId, row.productId) }
                        }.frame(maxWidth: .infinity, alignment: .leading).padding(10)
                        Divider()
                    }
                }
                .disclosureGroupStyle(.fullRow)
            }
            }
        } else {
            Text("Scope decisions are unavailable from this engine.").foregroundStyle(.secondary)
        }
    }

    private func matches(_ row: ReviewScopeFindingRow) -> Bool {
        (product == nil || product == row.productId)
            && (answer == nil || answer == row.answer)
            && (trigger.map { row.scopeReason.split(separator: "+").contains(Substring($0)) } ?? true)
    }

    private func answerCells(_ value: ReviewScopeAnswerCounts) -> [(String, Int64)] {
        [("in_scope", value.inScope), ("dropped", value.dropped), ("follow_up", value.followUp), ("unanswered", value.unanswered)]
    }

    private func triggerCells(_ value: ReviewScopeTriggerCounts) -> [(String, Int64)] {
        [("a", value.a), ("b", value.b), ("c", value.c), ("d", value.d)]
    }
}

extension ReviewScopeProductStats {
    var bucket: ReviewScopeStatsBucket {
        ReviewScopeStatsBucket(decisionsRaised: decisionsRaised, findingsHeld: findingsHeld,
                              byTrigger: byTrigger, byAnswer: byAnswer, byTriggerAnswer: byTriggerAnswer,
                              medianTimeToAnswerSecs: medianTimeToAnswerSecs, triggerRates: triggerRates, answerRates: answerRates)
    }
}

struct ReviewRejectionsView: View {
    var state: UsageRequestState<FindingDispositionReport>
    var products: [(id: String, name: String)] = []
    var reveal: (String, String) -> Void
    @State private var dimension = "Disposition"
    @State private var group: String?
    @State var showingFindings = false

    private var groups: [FindingRejectionGroup] {
        guard let stats = state.report?.stats else { return [] }
        switch dimension {
        case "Severity": return stats.bySeverity
        case "Reviewer source": return stats.bySource
        default: return stats.byDisposition
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Finding rejections").font(.headline)
            Text("All experiments. Counts and rates use revision work items created in the selected window, including their later dispositions. Counts use each finding’s latest disposition; the detail list preserves history. Scope dispositions are not rejections.")
                .font(.caption).foregroundStyle(.secondary)
            if let error = state.error { Text(error).foregroundStyle(.orange) }
            if state.loading { ProgressView("Loading finding rejections…") }
            if let report = state.report {
                let stats = report.stats
                ReviewDataTable(data: ReviewMetricTable(headers: ["Findings sent", "Rejected", "Rejection rate", "Decisions raised", "Upheld", "Overturned", "Unanswered", "Overturn rate"], rows: [
                    [String(stats.findingsTotal), String(stats.rejectedTotal), TokenUsageReviewFormatter.rate(stats.rejectionRate),
                     String(stats.confirmations.raised), String(stats.confirmations.confirmed), String(stats.confirmations.overturned),
                     String(stats.confirmations.pending), TokenUsageReviewFormatter.rate(stats.confirmations.overturnRate)],
                ]))
                Text("Overturn rate = overturned decisions / answered decisions. Unknown means no denominator; unanswered decisions remain unanswered.")
                    .font(.caption).foregroundStyle(.secondary)
                if report.rows.isEmpty { Text("No recorded finding dispositions in this cohort.").foregroundStyle(.secondary) }
                Text("By product").font(.headline)
                ReviewDataTable(data: TokenUsageReviewFormatter.rejectionProducts(stats.byProduct, products: products))
                Picker("Breakdown", selection: $dimension) {
                    ForEach(["Disposition", "Severity", "Reviewer source"], id: \.self) { Text($0).tag($0) }
                }.frame(maxWidth: 420)
                ReviewDataTable(data: TokenUsageReviewFormatter.rejectionGroups(groups))
                DisclosureGroup("Individual findings and evidence", isExpanded: $showingFindings) {
                    Picker("Group", selection: $group) {
                        Text("All groups").tag(String?.none)
                        ForEach(groups, id: \.key) { Text(TokenUsageReviewFormatter.label($0.key)).tag(Optional($0.key)) }
                    }.frame(maxWidth: 420)
                    ForEach(report.rows.filter(matches), id: \.id) { row in
                        VStack(alignment: .leading, spacing: 6) {
                            Text("\(row.findingId) · \(TokenUsageReviewFormatter.label(row.disposition)) · \(TokenUsageReviewFormatter.label(row.severity))").font(.headline)
                            Text("Sources: \(row.reviewerSources.joined(separator: ", ")) · Round \(row.reviewRound) · Owner: \(TokenUsageReviewFormatter.ownerAnswer(row))")
                            Text(row.evidence).textSelection(.enabled)
                            ReviewFindingLinks(name: row.workItemName, pr: row.prUrl) { reveal(row.workItemId, row.productId) }
                        }.frame(maxWidth: .infinity, alignment: .leading).padding(10)
                        Divider()
                    }
                }
                .disclosureGroupStyle(.fullRow)
            } else if !state.loading {
                Text("Finding rejections are unavailable.").foregroundStyle(.secondary)
            }
        }
        .onChange(of: dimension) { _, _ in group = nil }
        .onChange(of: state.report) { _, _ in
            if let group, !groups.contains(where: { $0.key == group }) { self.group = nil }
        }
    }

    private func matches(_ row: FindingDispositionRow) -> Bool {
        guard let group else { return true }
        switch dimension {
        case "Severity": return row.severity == group
        case "Reviewer source": return row.reviewerSources.contains(group)
        default: return row.disposition == group
        }
    }
}

struct ReviewFindingLinks: View {
    var name: String
    var pr: String?
    var reveal: () -> Void
    var body: some View {
        HStack {
            Button(name, action: reveal).buttonStyle(.link)
            if let pr, let url = URL(string: pr), url.scheme == "https" {
                Link("Pull request", destination: url)
            } else {
                Text("PR unknown").foregroundStyle(.secondary)
            }
        }
    }
}
