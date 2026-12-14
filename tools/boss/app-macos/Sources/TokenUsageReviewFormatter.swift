import Foundation

struct ReviewMetricTable: Equatable {
    var headers: [String]
    var rows: [[String]]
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

    static func counts(_ values: [ReviewLabelCount]) -> String {
        values.isEmpty ? "None recorded" : values.map { "\(label($0.label)): \($0.count)" }.joined(separator: "; ")
    }

    static func remediation(_ value: RemediationYield) -> [String] {
        [value.minted, value.changedCode, value.merged, value.changedCodeAndMerged, value.stillOpen].map(String.init)
    }

    static let remediationHeaders = ["Minted", "Changed code", "Merged", "Changed + merged", "Still open"]

    static func roles(_ rows: [ReviewYieldRoleRow]) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Role", "Reviews", "Unreadable", "Findings", "Critical", "High", "Medium", "Low", "Pass gate", "Always-on only", "Categories"], rows: rows.map {
            [label($0.role), String($0.reviews), String($0.unreadableReports), String($0.findings),
             String($0.bySeverity.critical), String($0.bySeverity.high), String($0.bySeverity.medium), String($0.bySeverity.low),
             String($0.passingGate), String($0.passingOnAlwaysOnCategoryOnly), counts($0.byCategory)]
        })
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

    static func postMerge(_ value: PostMergeYield) -> [String] {
        [value.batches, value.verdicts, value.findings, value.criticalOrHighFindings, value.passedGate].map(String.init)
            + remediation(value.remediation) + remediation(value.fromCriticalOrHigh)
    }

    static let postMergeHeaders = ["Post batches", "Verdicts", "Findings", "Critical / high", "Passed gate"]
        + remediationHeaders.map { "Follow-ups: " + $0 }
        + remediationHeaders.map { "Critical / high: " + $0 }

    static func deep(_ value: ReviewYieldDeep) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Criterion", "Rule", "Pre batches"] + postMergeHeaders, rows: value.criteria.map {
            [label($0.criterion), $0.rule, String($0.preMergeBatches)] + postMerge($0.postMerge)
        })
    }

    static func eligibility(_ value: ReviewYieldEligibility) -> ReviewMetricTable {
        ReviewMetricTable(headers: ["Size eligibility"] + postMergeHeaders, rows: [
            ["Stays eligible"] + postMerge(value.staysEligible),
            ["Would be excluded"] + postMerge(value.wouldBeExcluded),
            ["Unknown size"] + postMerge(value.unknownSize),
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
