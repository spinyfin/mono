import Foundation

extension WorkCardStatus {
    /// Wire states understood by the status builders. Unknown values keep the
    /// neutral fallback; recognized new states require exhaustive fixture rows.
    enum ReviewPhase: String, CaseIterable {
        case clean = "reviewed_all_clear"
        case cleanPending = "reviewed_clean_pending"
        case findings = "reviewed_with_findings"
        case running = "reviewing"
        case queued = "review_queued"
        case stale
        case notRequired = "review_not_required"
        case notReviewed = "not_reviewed"
        case unknown
    }

    enum CIPhase: String, CaseIterable {
        case passed = "success"
        case failed = "fail"
        case running = "in_progress"
        case unknown
    }

    enum CIRepairState: CaseIterable {
        case exhausted, repairing, stopped, undiagnosed
        var exhausted: Bool { self == .exhausted }
        var repairing: Bool { self == .repairing }
        var stopped: Bool { self == .stopped }
    }
}
