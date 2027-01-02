import BossClientProtocol
import Foundation

/// The design-plan disclosures captured on the work item the phone loaded.
/// Mirrors the Mac's Review projection so the same plan is displayed and
/// approved on both surfaces.
struct WorkDesignPlanSignoff: Equatable, Sendable {
    enum State: String, Equatable, Sendable {
        case pendingMerge = "pending_merge"
        case mergeRequested = "merge_requested"
        case staleHead = "stale_head"
        case approved = "approved"
    }

    struct Consent: Equatable, Sendable {
        let proposalID: String
        let prURL: String
        let reviewedHeadSHA: String
    }

    let state: State
    let proposalID: String
    let reviewedPRURL: String
    let reviewedPRHeadSHA: String
    let currentPRHeadSHA: String?
    let inScopeEntryCount: Int
    let deferredEntryCount: Int
    let estimatedChangedFiles: Int
    let estimatedChangedLines: Int
    let sizeSignoffRequired: Bool
    let sizeNote: String?
    let sizeSummary: String
    let scopeDecisions: [String]
    let approvalStatement: String
    let blocksMerge: Bool
    let mergeBlockedReason: String?

    init?(_ proto: Boss_Client_V1_DesignPlanMergeSignoff) {
        let state: State
        switch proto.state {
        case .pendingMerge: state = .pendingMerge
        case .mergeRequested: state = .mergeRequested
        case .staleHead: state = .staleHead
        case .approved: state = .approved
        case .unspecified, .UNRECOGNIZED: return nil
        }
        let sizeSummary = proto.sizeSummary.trimmingCharacters(in: .whitespacesAndNewlines)
        let approvalStatement = proto.approvalStatement.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !sizeSummary.isEmpty, !approvalStatement.isEmpty else { return nil }
        self.state = state
        proposalID = proto.proposalID
        reviewedPRURL = proto.reviewedPrURL
        reviewedPRHeadSHA = proto.reviewedPrHeadSha
        currentPRHeadSHA = proto.hasCurrentPrHeadSha ? proto.currentPrHeadSha : nil
        inScopeEntryCount = Int(exactly: proto.inScopeEntryCount) ?? 0
        deferredEntryCount = Int(exactly: proto.deferredEntryCount) ?? 0
        estimatedChangedFiles = Int(exactly: proto.estimatedChangedFiles) ?? 0
        estimatedChangedLines = Int(exactly: proto.estimatedChangedLines) ?? 0
        sizeSignoffRequired = proto.sizeSignoffRequired
        let note = proto.hasSizeNote ? proto.sizeNote.trimmingCharacters(in: .whitespacesAndNewlines) : ""
        sizeNote = note.isEmpty ? nil : note
        self.sizeSummary = sizeSummary
        scopeDecisions = proto.scopeDecisions
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        self.approvalStatement = approvalStatement
        blocksMerge = proto.blocksMerge
        let reason = proto.hasMergeBlockedReason
            ? proto.mergeBlockedReason.trimmingCharacters(in: .whitespacesAndNewlines)
            : ""
        mergeBlockedReason = reason.isEmpty ? nil : reason
    }

    var reviewedShortSHA: String {
        String(reviewedPRHeadSHA.prefix(7))
    }

    var consent: Consent {
        Consent(proposalID: proposalID, prURL: reviewedPRURL, reviewedHeadSHA: reviewedPRHeadSHA)
    }

    var headline: String {
        switch state {
        case .pendingMerge:
            switch (sizeSignoffRequired, !scopeDecisions.isEmpty) {
            case (true, true): return "Plan size & scope approved via Merge"
            case (true, false): return "Plan size approved via Merge"
            case (false, true): return "Scope decisions approved via Merge"
            case (false, false): return "Implementation plan disclosures"
            }
        case .mergeRequested:
            return "Plan size & scope approved for queued merge"
        case .staleHead:
            return "Plan disclosures outdated on updated PR"
        case .approved:
            return "Plan size & scope approved via Merge"
        }
    }

    /// Short confirmation copy: the full decisions are already readable in
    /// the scrolling sheet section, not truncated in the system alert.
    var confirmationSummary: String {
        let decisionText = scopeDecisions.isEmpty
            ? "No scope decisions"
            : "\(scopeDecisions.count) scope decision\(scopeDecisions.count == 1 ? "" : "s")"
        var summary = "Plan: \(sizeSummary)."
        if let sizeNote, !sizeNote.isEmpty {
            summary += " \(sizeNote)"
        }
        summary += " \(decisionText). Merging approves this plan"
        return summary + (scopeDecisions.isEmpty ? "." : " and these scope decisions.")
    }
}
