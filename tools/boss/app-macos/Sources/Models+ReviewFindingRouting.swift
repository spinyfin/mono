import Foundation

enum ReviewFindingAction: String, Codable, Hashable, CaseIterable, Sendable {
    case fixInPr = "fix_in_pr"
    case followUpAfterMerge = "follow_up_after_merge"

    var title: String {
        self == .fixInPr ? "Fix in this PR" : "Follow up after merge"
    }

    var requestType: String {
        self == .fixInPr ? "fix_non_blocking_review_findings" : "follow_up_non_blocking_review_findings"
    }
}

struct ReviewFindingDestination: Decodable, Hashable, Identifiable, Sendable {
    let workItemId: String
    let action: ReviewFindingAction
    let findingIds: [String]
    let kind: String
    let status: String
    let title: String
    var id: String { workItemId }
}

struct ReviewFindingRoutingSummary: Decodable, Hashable, Sendable {
    let verdictId: String
    let headSha: String
    let remainingCount: Int
    let routedCount: Int
    let totalCount: Int
    let destinations: [ReviewFindingDestination]?

    static func parse(_ value: Any?) -> Self? {
        guard let value else { return nil }
        return try? decodeReviewFindingPayload(Self.self, value)
    }
}

struct SelectableReviewFinding: Decodable, Hashable, Identifiable, Sendable {
    struct Route: Decodable, Hashable, Sendable {
        let destinationTaskId: String
        let action: ReviewFindingAction
        let destinationStatus: String
        let destinationTitle: String
    }

    let id: String
    let category: String
    let confidence: String
    let detail: String
    let file: String
    let severity: String
    let title: String
    let location: String?
    var route: Route?
}

struct ReviewFindingsSnapshot: Decodable, Sendable {
    let workItemId: String
    let verdictId: String
    let headSha: String
    let prUrl: String?
    let routingEnabled: Bool
    var findings: [SelectableReviewFinding]
    var destinations: [ReviewFindingDestination]?
}

struct ReviewFindingsRouted: Decodable, Sendable {
    let workItemId: String
    let verdictId: String
    let headSha: String
    let summary: ReviewFindingRoutingSummary
}

enum ReviewFindingReply: Sendable {
    case snapshot(ReviewFindingsSnapshot)
    case routed(ReviewFindingsRouted)
    case rejected(workItemId: String, message: String)

    var workItemId: String {
        switch self {
        case .snapshot(let snapshot): snapshot.workItemId
        case .routed(let routed): routed.workItemId
        case .rejected(let id, _): id
        }
    }
}

func decodeReviewFindingPayload<T: Decodable>(_ type: T.Type, _ value: Any) throws -> T {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(type, from: JSONSerialization.data(withJSONObject: value))
}
