import Foundation

struct ReviewMetricTable: Equatable {
    var headers: [String]
    var rows: [[String]]
    var tooltips: [[String?]] = []

    func tooltip(row: Int, column: Int) -> String? {
        guard row < tooltips.count, column < tooltips[row].count else { return nil }
        return tooltips[row][column]
    }
}

enum TokenUsageReviewFormatter {
    static func label(_ raw: String) -> String {
        switch raw {
        case "pre_merge_round_1": return "Pre-merge, round 1"
        case "pre_merge_round_2": return "Pre-merge, round 2"
        case "pre_merge_round_3_plus": return "Pre-merge, round 3 and later"
        case "post_merge": return "Post-merge"
        default: return raw.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    static func rate(_ value: Double?) -> String {
        guard let value, value.isFinite else { return "Unknown" }
        return value.formatted(.percent.precision(.fractionLength(1)))
    }

    static func duration(_ seconds: Int64?) -> String {
        guard let seconds else { return "Unknown" }
        return "\(seconds.formatted()) s"
    }

    static func sortedCategories(_ values: [ReviewLabelCount]) -> [ReviewLabelCount] {
        values.sorted { lhs, rhs in
            if lhs.count != rhs.count { return lhs.count > rhs.count }
            return label(lhs.label) < label(rhs.label)
        }
    }

    static func categorySummary(_ values: [ReviewLabelCount], limit: Int = 3) -> String {
        let sorted = sortedCategories(values)
        guard !sorted.isEmpty else { return "None recorded" }
        let head = sorted.prefix(limit).map { "\(label($0.label)): \($0.count)" }.joined(separator: "; ")
        let remaining = sorted.count - limit
        return remaining > 0 ? "\(head) (+\(remaining) more)" : head
    }

    static func categoryTooltip(_ values: [ReviewLabelCount]) -> String? {
        let sorted = sortedCategories(values)
        guard !sorted.isEmpty else { return nil }
        return sorted.map { "\(label($0.label)): \($0.count)" }.joined(separator: "\n")
    }

    static func counts(_ values: [ReviewLabelCount]) -> String {
        categorySummary(values)
    }

    static func remediation(_ value: RemediationYield) -> [String] {
        [value.minted, value.changedCode, value.merged, value.changedCodeAndMerged, value.stillOpen].map(String.init)
    }

    static let remediationHeaders = ["Minted", "Changed code", "Merged", "Changed + merged", "Still open"]

    static func roles(_ rows: [ReviewYieldRoleRow]) -> ReviewMetricTable {
        let formattedRows = rows.map {
            [label($0.role), String($0.reviews), String($0.unreadableReports), String($0.findings),
             String($0.bySeverity.critical), String($0.bySeverity.high), String($0.bySeverity.medium), String($0.bySeverity.low),
             String($0.passingGate), String($0.passingOnAlwaysOnCategoryOnly), categorySummary($0.byCategory)]
        }
        let tooltips = rows.map { row in
            Array(repeating: String?.none, count: 10) + [categoryTooltip(row.byCategory)]
        }
        return ReviewMetricTable(
            headers: ["Role", "Reviews", "Unreadable", "Findings", "Critical", "High", "Medium", "Low", "Pass gate", "Always-on only", "Categories"],
            rows: formattedRows,
            tooltips: tooltips
        )
    }

    static func roleCategories(_ rows: [ReviewYieldRoleRow]) -> ReviewMetricTable? {
        var totalsByRawLabel: [String: Int64] = [:]
        for row in rows {
            for entry in row.byCategory {
                totalsByRawLabel[entry.label, default: 0] += entry.count
            }
        }
        guard !totalsByRawLabel.isEmpty else { return nil }
        let sortedLabels = totalsByRawLabel.keys.sorted { lhs, rhs in
            let lCount = totalsByRawLabel[lhs, default: 0]
            let rCount = totalsByRawLabel[rhs, default: 0]
            if lCount != rCount { return lCount > rCount }
            return label(lhs) < label(rhs)
        }
        let showTotal = rows.count > 1
        let headers = ["Category"] + rows.map { label($0.role) } + (showTotal ? ["Total"] : [])
        let roleLookup = rows.map { row in
            Dictionary(row.byCategory.map { ($0.label, $0.count) }, uniquingKeysWith: +)
        }
        let tableRows = sortedLabels.map { rawLabel in
            let counts = roleLookup.map { String($0[rawLabel, default: 0]) }
            let total = totalsByRawLabel[rawLabel, default: 0]
            return [label(rawLabel)] + counts + (showTotal ? [String(total)] : [])
        }
        return ReviewMetricTable(headers: headers, rows: tableRows)
    }

    static func roleRemediations(_ rows: [ReviewYieldRoleRow]) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Role / remediation"] + remediationHeaders, rows: rows.flatMap {
            [[label($0.role) + " / revisions"] + remediation($0.revisions),
             [label($0.role) + " / follow-ups"] + remediation($0.followups)]
        })
    }

    static func decisions(_ value: ReviewYieldDecisions) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Decision metric", "Count"], rows: [
            ["Verdicts", String(value.verdicts)],
            ["Unreadable verdicts (gate basis unknown)", String(value.unreadableVerdicts)],
            ["Passed revision gate", String(value.passedGate)],
            ["Passed on critical / high", String(value.passedOnCriticalOrHigh)],
            ["Passed on always-on category only", String(value.passedOnAlwaysOnCategoryOnly)],
            ["Remediations without source attribution", String(value.remediationsWithoutSourceAttribution)],
        ] + value.gateOutcomes.map { ["Gate outcome: " + label($0.label), String($0.count)] })
    }

    static func decisionRemediations(_ value: ReviewYieldDecisions) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Decision remediation"] + remediationHeaders, rows: [
            ["Revisions"] + remediation(value.revisions),
            ["Follow-ups"] + remediation(value.followups),
            ["From critical / high"] + remediation(value.fromCriticalOrHigh),
            ["From always-on category only"] + remediation(value.fromAlwaysOnCategoryOnly),
        ])
    }

    static func postMergeSummary(_ value: PostMergeYield) -> [String] {
        [value.batches, value.verdicts, value.findings, value.criticalOrHighFindings, value.passedGate].map(String.init)
    }

    static let postMergeSummaryHeaders = ["Post batches", "Verdicts", "Findings", "Critical / high", "Passed gate"]

    static func deep(_ value: ReviewYieldDeep) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Criterion", "Rule", "Pre batches"] + postMergeSummaryHeaders, rows: value.criteria.map {
            [label($0.criterion), $0.rule, String($0.preMergeBatches)] + postMergeSummary($0.postMerge)
        })
    }

    static func deepRemediations(_ value: ReviewYieldDeep) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Criterion / remediation"] + remediationHeaders, rows: value.criteria.flatMap {
            [[label($0.criterion) + " / follow-ups"] + remediation($0.postMerge.remediation),
             [label($0.criterion) + " / critical / high"] + remediation($0.postMerge.fromCriticalOrHigh)]
        })
    }

    static func eligibility(_ value: ReviewYieldEligibility) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Size eligibility"] + postMergeSummaryHeaders, rows: [
            ["Stays eligible"] + postMergeSummary(value.staysEligible),
            ["Would be excluded"] + postMergeSummary(value.wouldBeExcluded),
            ["Unknown size"] + postMergeSummary(value.unknownSize),
        ])
    }

    static func eligibilityRemediations(_ value: ReviewYieldEligibility) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Size eligibility / remediation"] + remediationHeaders, rows: [
            ["Stays eligible / follow-ups"] + remediation(value.staysEligible.remediation),
            ["Stays eligible / critical / high"] + remediation(value.staysEligible.fromCriticalOrHigh),
            ["Would be excluded / follow-ups"] + remediation(value.wouldBeExcluded.remediation),
            ["Would be excluded / critical / high"] + remediation(value.wouldBeExcluded.fromCriticalOrHigh),
            ["Unknown size / follow-ups"] + remediation(value.unknownSize.remediation),
            ["Unknown size / critical / high"] + remediation(value.unknownSize.fromCriticalOrHigh),
        ])
    }

    static func ownerAnswer(_ row: FindingDispositionRow) -> String {
        if let answer = row.ownerAnswer { return label(answer) }
        return row.triggeredConfirmation ? "Unanswered" : "Not requested"
    }

    static func rejectionProducts(_ values: [FindingRejectionGroup], products: [(id: String, name: String)]) -> ReviewMetricTable {
        rejectionGroups(values) { key in products.first { $0.id == key }?.name ?? key }
    }

    static func rejectionGroups(_ values: [FindingRejectionGroup], name: (String) -> String = label) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Group", "Findings sent", "Rejected", "Rejection rate"], rows: values.map {
            [name($0.key), $0.findings.map(String.init) ?? "Unknown", String($0.rejected), rate($0.rejectionRate)]
        })
    }
}
