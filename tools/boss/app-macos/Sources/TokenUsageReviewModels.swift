import Foundation

// Wire read models shared with the engine reports. Counts are never computed here.

struct ReviewLabelCount: Codable, Equatable, Sendable {
    var label: String
    var count: Int64
}

struct SeverityCounts: Codable, Equatable, Sendable {
    var critical: Int64
    var high: Int64
    var medium: Int64
    var low: Int64
}

struct RemediationYield: Codable, Equatable, Sendable {
    var minted: Int64
    var stillOpen: Int64
    var changedCode: Int64
    var merged: Int64
    var changedCodeAndMerged: Int64
}

struct ReviewYieldRoleRow: Codable, Equatable, Sendable {
    var role: String
    var reviews: Int64
    var unreadableReports: Int64
    var findings: Int64
    var bySeverity: SeverityCounts
    var passingGate: Int64
    var passingOnAlwaysOnCategoryOnly: Int64
    var byCategory: [ReviewLabelCount]
    var revisions: RemediationYield
    var followups: RemediationYield
}

struct ReviewYieldDecisions: Codable, Equatable, Sendable {
    var remediationsWithoutSourceAttribution: Int64
    var verdicts: Int64
    var unreadableVerdicts: Int64
    var passedGate: Int64
    var passedOnCriticalOrHigh: Int64
    var passedOnAlwaysOnCategoryOnly: Int64
    var gateOutcomes: [ReviewLabelCount]
    var revisions: RemediationYield
    var followups: RemediationYield
    var fromCriticalOrHigh: RemediationYield
    var fromAlwaysOnCategoryOnly: RemediationYield
}

struct ReviewYieldPhaseReport: Codable, Equatable, Sendable {
    var phase: String
    var decisions: ReviewYieldDecisions
    var batches: Int64
    var batchesWithoutVerdict: Int64
    var roles: [ReviewYieldRoleRow]
}

struct PostMergeYield: Codable, Equatable, Sendable {
    var batches: Int64
    var verdicts: Int64
    var findings: Int64
    var criticalOrHighFindings: Int64
    var passedGate: Int64
    var remediation: RemediationYield
    var fromCriticalOrHigh: RemediationYield
}

struct DeepCriterionRow: Codable, Equatable, Sendable {
    var criterion: String
    var rule: String
    var preMergeBatches: Int64
    var postMerge: PostMergeYield
}

struct ReviewYieldDeep: Codable, Equatable, Sendable {
    var preMergeBatches: Int64
    var postMergeBatches: Int64
    var noCurrentCriterion: Int64
    var unreadableClassifications: Int64
    var criteria: [DeepCriterionRow]
}

struct ReviewYieldEligibility: Codable, Equatable, Sendable {
    var rule: String
    var staysEligible: PostMergeYield
    var wouldBeExcluded: PostMergeYield
    var unknownSize: PostMergeYield
}

struct ReviewYieldArmReport: Codable, Equatable, Sendable {
    var arm: String?
    var deep: ReviewYieldDeep
    var postMergeEligibility: ReviewYieldEligibility
    var batches: Int64
    var phases: [ReviewYieldPhaseReport]
}

struct ReviewYieldReport: Codable, Equatable, Sendable {
    var scopeDecisions: ReviewScopeStatsReport?
    var generatedAtEpochS: Int64
    var sinceEpochS: Int64
    var untilEpochS: Int64
    var experiment: String?
    var arms: [ReviewYieldArmReport]
    var notes: [String]
}

struct FindingDispositionRow: Codable, Equatable, Sendable {
    var id: String
    var workItemId: String
    var workItemShortId: Int64?
    var workItemName: String
    var productId: String
    var prUrl: String?
    var reviewRound: Int64
    var findingId: String
    var severity: String
    var reviewerSources: [String]
    var disposition: String
    var evidence: String
    var triggeredConfirmation: Bool
    var confirmationQuestionId: String?
    var ownerAnswer: String?
    var ownerAnsweredAt: String?
    var createdAt: String
}

struct FindingRejectionGroup: Codable, Equatable, Sendable {
    var key: String
    var findings: Int64?
    var rejected: Int64
    var rejectionRate: Double?
}

struct FindingConfirmationStats: Codable, Equatable, Sendable {
    var raised: Int64
    var confirmed: Int64
    var overturned: Int64
    var pending: Int64
    var overturnRate: Double?
}

struct FindingDispositionStats: Codable, Equatable, Sendable {
    var findingsTotal: Int64
    var rejectedTotal: Int64
    var rejectionRate: Double?
    var byProduct: [FindingRejectionGroup]
    var bySeverity: [FindingRejectionGroup]
    var byDisposition: [FindingRejectionGroup]
    var bySource: [FindingRejectionGroup]
    var confirmations: FindingConfirmationStats
}

struct FindingDispositionReport: Codable, Equatable, Sendable {
    var rows: [FindingDispositionRow]
    var stats: FindingDispositionStats
}

struct ReviewScopeTriggerCounts: Codable, Equatable, Sendable {
    var a: Int64
    var b: Int64
    var c: Int64
    var d: Int64
}

struct ReviewScopeAnswerCounts: Codable, Equatable, Sendable {
    var inScope: Int64
    var dropped: Int64
    var followUp: Int64
    var unanswered: Int64
}

struct ReviewScopeStatsBucket: Codable, Equatable, Sendable {
    var decisionsRaised: Int64
    var findingsHeld: Int64
    var byTrigger: ReviewScopeTriggerCounts
    var byAnswer: ReviewScopeAnswerCounts
    var byTriggerAnswer: [String: ReviewScopeAnswerCounts]
    var medianTimeToAnswerSecs: Int64?
    var triggerRates: [String: Double?]
    var answerRates: [String: Double?]
}

struct ReviewScopeProductStats: Codable, Equatable, Sendable {
    var productId: String
    var productName: String
    var productSlug: String
    var decisionsRaised: Int64
    var findingsHeld: Int64
    var byTrigger: ReviewScopeTriggerCounts
    var byAnswer: ReviewScopeAnswerCounts
    var byTriggerAnswer: [String: ReviewScopeAnswerCounts]
    var medianTimeToAnswerSecs: Int64?
    var triggerRates: [String: Double?]
    var answerRates: [String: Double?]
}

struct ReviewScopeStatsReport: Codable, Equatable, Sendable {
    var sinceEpochS: Int64?
    var untilEpochS: Int64?
    var products: [ReviewScopeProductStats]
    var totals: ReviewScopeStatsBucket
    var rows: [ReviewScopeFindingRow]
}

struct ReviewScopeFindingRow: Codable, Equatable, Sendable {
    var id: String
    var productId: String
    var workItemId: String
    var workItemName: String
    var prUrl: String?
    var findingId: String
    var findingTitle: String
    var scopeReason: String
    var answer: String
    var raisedAt: Int64
    var timeToAnswerSecs: Int64?
}

extension ReviewYieldReport {
    static func parse(_ value: Any) -> ReviewYieldReport? { ReviewReportDecoder.decode(value) }
}
extension FindingDispositionReport {
    static func parse(_ value: Any) -> FindingDispositionReport? { ReviewReportDecoder.decode(value) }
}
enum ReviewReportDecoder {
    static func decode<T: Decodable>(_ value: Any) -> T? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value) else { return nil }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(T.self, from: data)
    }
}
