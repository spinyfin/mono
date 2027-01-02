import Foundation

/// What worker signal created a `gatekeeper_events` row.
/// Mirrors `boss_protocol::GatekeeperTriggerKind`; unknown future wire values
/// stay representable rather than failing the digest parse.
enum GatekeeperTriggerKind: Equatable, Hashable, Sendable {
    case operatorQuestion
    case unparkableQuestion
    case declaredBlocked
    case liveBlocked
    case effortEscalation
    case ciAmbiguousClassification
    case ciFairTestJudgement
    case ciExhaustedBudget
    case followupProposals
    case deferredScope
    case candidateReview
    case projectPlanReview
    case unknown(String)

    init(rawValue: String) {
        switch rawValue {
        case "operator_question": self = .operatorQuestion
        case "unparkable_question": self = .unparkableQuestion
        case "declared_blocked": self = .declaredBlocked
        case "live_blocked": self = .liveBlocked
        case "effort_escalation": self = .effortEscalation
        case "ci_ambiguous_classification": self = .ciAmbiguousClassification
        case "ci_fair_test_judgement": self = .ciFairTestJudgement
        case "ci_exhausted_budget": self = .ciExhaustedBudget
        case "followup_proposals": self = .followupProposals
        case "deferred_scope": self = .deferredScope
        case "candidate_review": self = .candidateReview
        case "project_plan_review": self = .projectPlanReview
        default: self = .unknown(rawValue)
        }
    }

    var rawValue: String {
        switch self {
        case .operatorQuestion: return "operator_question"
        case .unparkableQuestion: return "unparkable_question"
        case .declaredBlocked: return "declared_blocked"
        case .liveBlocked: return "live_blocked"
        case .effortEscalation: return "effort_escalation"
        case .ciAmbiguousClassification: return "ci_ambiguous_classification"
        case .ciFairTestJudgement: return "ci_fair_test_judgement"
        case .ciExhaustedBudget: return "ci_exhausted_budget"
        case .followupProposals: return "followup_proposals"
        case .deferredScope: return "deferred_scope"
        case .candidateReview: return "candidate_review"
        case .projectPlanReview: return "project_plan_review"
        case .unknown(let raw): return raw
        }
    }

    var displayLabel: String {
        switch self {
        case .operatorQuestion: return "Worker question"
        case .unparkableQuestion: return "Unparkable question"
        case .declaredBlocked: return "Declared blocked"
        case .liveBlocked: return "Live blocker"
        case .effortEscalation: return "Effort escalation"
        case .ciAmbiguousClassification: return "CI failure classification"
        case .ciFairTestJudgement: return "CI fair-test judgement"
        case .ciExhaustedBudget: return "CI retry budget"
        case .followupProposals: return "Follow-up proposals"
        case .deferredScope: return "Deferred scope"
        case .candidateReview: return "Candidate review"
        case .projectPlanReview: return "Project plan review"
        case .unknown(let raw): return raw.replacingOccurrences(of: "_", with: " ")
        }
    }
}

/// Lifecycle state of a `gatekeeper_events` row.
/// Mirrors `boss_protocol::GatekeeperEventState`.
enum GatekeeperEventState: Equatable, Hashable, Sendable {
    case queued
    case evaluating
    case resolved
    case passthrough
    case unknown(String)

    init(rawValue: String) {
        switch rawValue {
        case "queued": self = .queued
        case "evaluating": self = .evaluating
        case "resolved": self = .resolved
        case "passthrough": self = .passthrough
        default: self = .unknown(rawValue)
        }
    }

    var rawValue: String {
        switch self {
        case .queued: return "queued"
        case .evaluating: return "evaluating"
        case .resolved: return "resolved"
        case .passthrough: return "passthrough"
        case .unknown(let raw): return raw
        }
    }

    var isActive: Bool {
        self == .queued || self == .evaluating
    }
}

/// Terminal disposition of a `gatekeeper_events` row.
/// Mirrors `boss_protocol::GatekeeperDisposition`.
enum GatekeeperDisposition: Equatable, Hashable, Sendable {
    case answered
    case pushedBack
    case reBriefed
    case forwarded
    case raisedCard
    case supersededByOperator
    case questionWithdrawn
    case passthroughUnavailable
    case passthroughTimeout
    case passthroughLoopCap
    case passthroughRateLimit
    case unknown(String)

    init(rawValue: String) {
        switch rawValue {
        case "answered": self = .answered
        case "pushed_back": self = .pushedBack
        case "re_briefed": self = .reBriefed
        case "forwarded": self = .forwarded
        case "raised_card": self = .raisedCard
        case "superseded_by_operator": self = .supersededByOperator
        case "question_withdrawn": self = .questionWithdrawn
        case "passthrough_unavailable": self = .passthroughUnavailable
        case "passthrough_timeout": self = .passthroughTimeout
        case "passthrough_loop_cap": self = .passthroughLoopCap
        case "passthrough_rate_limit": self = .passthroughRateLimit
        default: self = .unknown(rawValue)
        }
    }

    var rawValue: String {
        switch self {
        case .answered: return "answered"
        case .pushedBack: return "pushed_back"
        case .reBriefed: return "re_briefed"
        case .forwarded: return "forwarded"
        case .raisedCard: return "raised_card"
        case .supersededByOperator: return "superseded_by_operator"
        case .questionWithdrawn: return "question_withdrawn"
        case .passthroughUnavailable: return "passthrough_unavailable"
        case .passthroughTimeout: return "passthrough_timeout"
        case .passthroughLoopCap: return "passthrough_loop_cap"
        case .passthroughRateLimit: return "passthrough_rate_limit"
        case .unknown(let raw): return raw
        }
    }

    var isPassthrough: Bool {
        switch self {
        case .passthroughUnavailable, .passthroughTimeout, .passthroughLoopCap, .passthroughRateLimit:
            return true
        default:
            return false
        }
    }

    var displayLabel: String {
        switch self {
        case .answered: return "Answered"
        case .pushedBack: return "Pushed back"
        case .reBriefed: return "Re-briefed"
        case .forwarded: return "Forwarded"
        case .raisedCard: return "Raised card"
        case .supersededByOperator: return "Superseded"
        case .questionWithdrawn: return "Withdrawn"
        case .passthroughUnavailable: return "Bypassed (unavailable)"
        case .passthroughTimeout: return "Bypassed (timeout)"
        case .passthroughLoopCap: return "Bypassed (loop cap)"
        case .passthroughRateLimit: return "Bypassed (rate limit)"
        case .unknown(let raw): return raw.replacingOccurrences(of: "_", with: " ")
        }
    }
}

/// Engine-recorded mutation kinds in `gatekeeper_actions`.
/// Mirrors `boss_protocol::GatekeeperActionKind`.
enum GatekeeperActionKind: Equatable, Hashable, Sendable {
    case resolveEvent
    case writeNotes
    case updateBrief
    case updateEffort
    case probeLiveWorker
    case stopWorker
    case restartWorker
    case createPrerequisite
    case createFollowup
    case createRevision
    case addDependency
    case removeDependency
    case forwardCard
    case raiseCard
    case retryCiJob
    case bossBugLimit
    case linkBossBug
    case fileBossBug
    case searchBossBugs
    case requestCriticalPriority
    case unknown(String)

    init(rawValue: String) {
        switch rawValue {
        case "resolve_event": self = .resolveEvent
        case "write_notes": self = .writeNotes
        case "update_brief": self = .updateBrief
        case "update_effort": self = .updateEffort
        case "probe_live_worker": self = .probeLiveWorker
        case "stop_worker": self = .stopWorker
        case "restart_worker": self = .restartWorker
        case "create_prerequisite": self = .createPrerequisite
        case "create_followup": self = .createFollowup
        case "create_revision": self = .createRevision
        case "add_dependency": self = .addDependency
        case "remove_dependency": self = .removeDependency
        case "forward_card": self = .forwardCard
        case "raise_card": self = .raiseCard
        case "retry_ci_job": self = .retryCiJob
        case "boss_bug_limit": self = .bossBugLimit
        case "link_boss_bug": self = .linkBossBug
        case "file_boss_bug": self = .fileBossBug
        case "search_boss_bugs": self = .searchBossBugs
        case "request_critical_priority": self = .requestCriticalPriority
        default: self = .unknown(rawValue)
        }
    }

    var rawValue: String {
        switch self {
        case .resolveEvent: return "resolve_event"
        case .writeNotes: return "write_notes"
        case .updateBrief: return "update_brief"
        case .updateEffort: return "update_effort"
        case .probeLiveWorker: return "probe_live_worker"
        case .stopWorker: return "stop_worker"
        case .restartWorker: return "restart_worker"
        case .createPrerequisite: return "create_prerequisite"
        case .createFollowup: return "create_followup"
        case .createRevision: return "create_revision"
        case .addDependency: return "add_dependency"
        case .removeDependency: return "remove_dependency"
        case .forwardCard: return "forward_card"
        case .raiseCard: return "raise_card"
        case .retryCiJob: return "retry_ci_job"
        case .bossBugLimit: return "boss_bug_limit"
        case .linkBossBug: return "link_boss_bug"
        case .fileBossBug: return "file_boss_bug"
        case .searchBossBugs: return "search_boss_bugs"
        case .requestCriticalPriority: return "request_critical_priority"
        case .unknown(let raw): return raw
        }
    }

    var chipLabel: String {
        switch self {
        case .updateBrief: return "Edited brief"
        case .updateEffort: return "Updated effort"
        case .createPrerequisite: return "Created prerequisite"
        case .createFollowup: return "Created follow-up"
        case .createRevision: return "Created revision"
        case .addDependency: return "Linked prerequisite"
        case .removeDependency: return "Removed dependency"
        case .forwardCard: return "Rewrote card"
        case .raiseCard: return "Raised card"
        case .retryCiJob: return "Retried CI job"
        case .bossBugLimit: return "Bug filing cap reached"
        case .linkBossBug: return "Existing bug"
        case .fileBossBug: return "Filed bug"
        case .searchBossBugs: return "Searched Boss bugs"
        case .requestCriticalPriority: return "Requested critical priority"
        case .probeLiveWorker: return "Probed worker"
        case .stopWorker: return "Stopped worker"
        case .restartWorker: return "Restarted worker"
        case .writeNotes: return "Updated notes"
        case .resolveEvent: return "Resolved"
        case .unknown(let raw): return raw.replacingOccurrences(of: "_", with: " ")
        }
    }

    var systemImage: String {
        switch self {
        case .updateBrief: return "pencil.line"
        case .updateEffort: return "dial.medium"
        case .createPrerequisite: return "plus.square.on.square"
        case .createFollowup: return "arrow.uturn.right.square"
        case .createRevision: return "arrow.triangle.branch"
        case .addDependency: return "link"
        case .removeDependency: return "minus.circle"
        case .forwardCard: return "rectangle.and.pencil.and.ellipsis"
        case .raiseCard: return "questionmark.bubble"
        case .retryCiJob: return "arrow.clockwise"
        case .bossBugLimit: return "exclamationmark.circle"
        case .linkBossBug: return "link"
        case .fileBossBug: return "ladybug"
        case .searchBossBugs: return "magnifyingglass"
        case .requestCriticalPriority: return "exclamationmark.triangle"
        case .probeLiveWorker: return "bubble.left.and.text.bubble.right"
        case .stopWorker: return "stop.circle"
        case .restartWorker: return "arrow.clockwise"
        case .writeNotes: return "note.text"
        case .resolveEvent: return "checkmark.circle"
        case .unknown: return "bolt.circle"
        }
    }

    /// Whether this action represents a substantive mutation worth surfacing
    /// as a compact chip in collapsed rows (generic `resolve_event` and
    /// `write_notes` stay visible in the expanded action list).
    var isHeadlineChip: Bool {
        switch self {
        case .resolveEvent, .writeNotes, .searchBossBugs:
            return false
        default:
            return true
        }
    }
}

/// Engine-resolved identity, including subjects outside the loaded board.
struct GatekeeperSubject: Equatable, Hashable, Sendable {
    let productSlug: String
    let shortID: Int
    let name: String

    var label: String { "\(productSlug)/T\(shortID) · \(name)" }
}

/// One durable row in `gatekeeper_events`.
struct GatekeeperEvent: Identifiable, Equatable, Hashable, Sendable {
    let id: String
    let workItemID: String
    let productID: String
    let executionID: String
    let createdAt: String
    let originalPayloadJSON: String
    let state: GatekeeperEventState
    let taskDescriptionSHA256: String
    let taskSnapshotUpdatedAt: String
    let triggerKind: GatekeeperTriggerKind
    let decisionSummary: String?
    let disposition: GatekeeperDisposition?
    let operatorQuestionID: String?
    let proposalID: String?
    let resolvedAt: String?
    let resultQuestionID: String?
    let startedAt: String?
    /// Engine-authored headline (`GatekeeperEvent.status_label`). Frontends
    /// display this instead of keeping a second withdrawn-reason table.
    ///
    /// Stored as a plain optional so the memberwise initializer takes
    /// `statusLabel:` (a `let` default of `nil` would omit the parameter
    /// and reject the digest parser).
    let statusLabel: String?
    var subject: GatekeeperSubject? = nil

    var isPassthrough: Bool {
        disposition != .questionWithdrawn && (state == .passthrough || (disposition?.isPassthrough ?? false))
    }

    var createdDate: Date? {
        AutomationTime.parse(createdAt)
    }

    var resolvedDate: Date? {
        resolvedAt.flatMap(AutomationTime.parse)
    }

    var statusBadgeLabel: String {
        if disposition == .questionWithdrawn, let statusLabel, !statusLabel.isEmpty {
            return statusLabel
        }
        if disposition == .questionWithdrawn {
            let reason = (decisionSummary ?? "unknown reason")
                .replacingOccurrences(of: "question withdrawn: ", with: "")
                .replacingOccurrences(of: "_", with: " ")
            return "Withdrawn: \(reason)"
        }
        if let disposition {
            return disposition.displayLabel
        }
        switch state {
        case .queued: return "Queued"
        case .evaluating: return "Evaluating"
        case .passthrough: return "Bypassed"
        case .resolved: return "Resolved"
        case .unknown(let raw): return raw.replacingOccurrences(of: "_", with: " ")
        }
    }
}

/// One durable audit row in `gatekeeper_actions`.
struct GatekeeperAction: Identifiable, Equatable, Hashable, Sendable {
    let id: String
    let gatekeeperEventID: String
    let actionKind: GatekeeperActionKind
    let createdAt: String
    let detailJSON: String
    let targetID: String
}

/// One gatekeeper event paired with its recorded engine actions.
struct GatekeeperEventDetail: Identifiable, Equatable, Hashable, Sendable {
    let event: GatekeeperEvent
    let actions: [GatekeeperAction]

    var id: String { event.id }

    func targetProductID(_ targetID: String) -> String {
        for action in actions where action.targetID == targetID
            && (action.actionKind == .fileBossBug || action.actionKind == .linkBossBug) {
            if let data = action.detailJSON.data(using: .utf8),
               let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let productID = object["product_id"] as? String {
                return productID
            }
        }
        return event.productID
    }

    /// Deduplicated substantive action chips in chronological order.
    var headlineActionChips: [GatekeeperHeadlineChip] {
        var seen: Set<GatekeeperHeadlineChip> = []
        var result: [GatekeeperHeadlineChip] = []
        for action in actions where action.actionKind.isHeadlineChip {
            let chip = GatekeeperHeadlineChip(
                kind: action.actionKind,
                label: GatekeeperActionDetailPresentation.parse(action: action).chipLabel
            )
            if seen.insert(chip).inserted {
                result.append(chip)
            }
        }
        return result
    }
}

/// One collapsed-row chip. The label can differ between actions of one kind
/// (a priority-only update is not an effort update).
struct GatekeeperHeadlineChip: Hashable, Sendable {
    let kind: GatekeeperActionKind
    let label: String
}

/// Full reply payload for `GetGatekeeperDigest`.
struct GatekeeperDigest: Equatable, Hashable, Sendable {
    let events: [GatekeeperEventDetail]
    let notes: String
    /// Engine-computed count of items still waiting on the owner. Independent
    /// of `events` length. Defaults to 0 when the field is absent.
    var ownerPendingCount: Int = 0

    static let empty = GatekeeperDigest(events: [], notes: "")
}

/// Time window selector in the full Gatekeeper Digest window.
enum GatekeeperTimeWindow: String, CaseIterable, Identifiable, Equatable, Hashable, Sendable {
    case hours24 = "24h"
    case days7 = "7d"
    case days30 = "30d"

    var id: String { rawValue }
    var label: String { rawValue }

    var durationSeconds: TimeInterval {
        switch self {
        case .hours24: return 24 * 60 * 60
        case .days7: return 7 * 24 * 60 * 60
        case .days30: return 30 * 24 * 60 * 60
        }
    }

    func includes(event: GatekeeperEvent, now: Date) -> Bool {
        guard let created = event.createdDate else { return true }
        return now.timeIntervalSince(created) <= durationSeconds
    }
}

/// Disposition filter pills shared between the titlebar popover and full window.
enum GatekeeperDigestFilter: String, CaseIterable, Identifiable, Equatable, Hashable, Sendable {
    case all
    case answered
    case pushedBack
    case forwarded
    case bypassed

    var id: String { rawValue }

    var label: String {
        switch self {
        case .all: return "All"
        case .answered: return "Answered"
        case .pushedBack: return "Pushed back"
        case .forwarded: return "Forwarded"
        case .bypassed: return "Bypassed"
        }
    }

    func matches(_ event: GatekeeperEvent) -> Bool {
        switch self {
        case .all:
            return true
        case .answered:
            return event.disposition == .answered || event.disposition == .reBriefed
        case .pushedBack:
            return event.disposition == .pushedBack
        case .forwarded:
            return event.disposition == .forwarded || event.disposition == .raisedCard
        case .bypassed:
            return event.isPassthrough
        }
    }
}

/// Aggregated counts over a filtered time window (and optional product scope).
struct GatekeeperDigestSummary: Equatable, Sendable {
    let window: GatekeeperTimeWindow
    let total: Int
    let answered: Int
    let reBriefed: Int
    let pushedBack: Int
    let forwarded: Int
    let bypassed: Int
    let inFlight: Int
    let superseded: Int

    var isTruncated: Bool = false

    var truncationCaption: String? {
        isTruncated ? "Showing the most recent 100 events; older activity in this period is not included. Counts describe the events shown." : nil
    }

    var answeredBucketCount: Int { answered + reBriefed }

    func count(for filter: GatekeeperDigestFilter) -> Int {
        switch filter {
        case .all: return total
        case .answered: return answeredBucketCount
        case .pushedBack: return pushedBack
        case .forwarded: return forwarded
        case .bypassed: return bypassed
        }
    }

    /// Headline string rendered at the top of the popover and window, e.g.:
    /// `"12 questions (24h): 9 answered, 2 pushed back, 1 forwarded"`.
    var headline: String {
        if isTruncated { return "Recent activity (\(window.label)): \(total) questions shown" }
        let noun = total == 1 ? "question" : "questions"
        var parts: [String] = []
        if answeredBucketCount > 0 { parts.append("\(answeredBucketCount) answered") }
        if pushedBack > 0 { parts.append("\(pushedBack) pushed back") }
        if forwarded > 0 { parts.append("\(forwarded) forwarded") }
        if bypassed > 0 { parts.append("\(bypassed) bypassed") }
        if inFlight > 0 { parts.append("\(inFlight) evaluating") }
        if superseded > 0 { parts.append("\(superseded) superseded") }
        if parts.isEmpty {
            return "\(total) \(noun) (\(window.label))"
        }
        return "\(total) \(noun) (\(window.label)): \(parts.joined(separator: ", "))"
    }

    static func compute(
        from details: [GatekeeperEventDetail],
        window: GatekeeperTimeWindow,
        productID: String? = nil,
        now: Date,
        limit: Int = 100
    ) -> GatekeeperDigestSummary {
        var total = 0
        var answered = 0
        var reBriefed = 0
        var pushedBack = 0
        var forwarded = 0
        var bypassed = 0
        var inFlight = 0
        var superseded = 0

        for detail in details {
            let event = detail.event
            if let productID, event.productID != productID { continue }
            guard window.includes(event: event, now: now) else { continue }
            total += 1
            if event.isPassthrough {
                bypassed += 1
            } else if let disposition = event.disposition {
                switch disposition {
                case .answered: answered += 1
                case .reBriefed: reBriefed += 1
                case .pushedBack: pushedBack += 1
                case .forwarded, .raisedCard: forwarded += 1
                case .supersededByOperator: superseded += 1
                case .passthroughUnavailable, .passthroughTimeout, .passthroughLoopCap, .passthroughRateLimit:
                    bypassed += 1
                case .questionWithdrawn, .unknown:
                    break
                }
            } else if event.state.isActive {
                inFlight += 1
            }
        }

        return GatekeeperDigestSummary(
            window: window,
            total: total,
            answered: answered,
            reBriefed: reBriefed,
            pushedBack: pushedBack,
            forwarded: forwarded,
            bypassed: bypassed,
            inFlight: inFlight,
            superseded: superseded,
            isTruncated: details.count == limit && (details.compactMap { $0.event.createdDate }.min().map { $0 > now.addingTimeInterval(-window.durationSeconds) } ?? true)
        )
    }
}

/// Pure chrome rules for the titlebar button, popover, and window filtering.
/// Tested directly without a SwiftUI host (mirrors `BackgroundWorkToolbarChrome`).
enum GatekeeperDigestChrome {
    /// Popover shows the most recent rows in the 24h window; full history lives
    /// in the dedicated Gatekeeper Digest window.
    static let popoverRowLimit = 12

    /// Highlighted in orange whenever degraded passthrough occurred in the 24h
    /// window or the engine reports `bg_coordinator_unhealthy`.
    static func isDegraded(summary24h: GatekeeperDigestSummary, isUnhealthy: Bool) -> Bool {
        summary24h.bypassed > 0 || isUnhealthy
    }

    /// Exact count of items still waiting on the owner. Coordinator health
    /// remains visible through the shield, tooltip, and popover at zero.
    static func badgeText(ownerPendingCount: Int) -> String? {
        ownerPendingCount > 0 ? String(ownerPendingCount) : nil
    }

    /// Spoken label and tooltip copy for the titlebar button.
    static func accessibilityLabel(
        ownerPendingCount: Int,
        summary24h: GatekeeperDigestSummary,
        isUnhealthy: Bool
    ) -> String {
        if isUnhealthy && ownerPendingCount == 0 {
            return "Background coordinator activity: coordinator unavailable"
        }
        if ownerPendingCount == 0 {
            return "Background coordinator activity: \(summary24h.headline)"
        }
        let noun = ownerPendingCount == 1 ? "item needs" : "items need"
        if isDegraded(summary24h: summary24h, isUnhealthy: isUnhealthy) {
            return "Background coordinator activity (degraded): \(ownerPendingCount) \(noun) your attention. \(summary24h.headline)"
        }
        return "Background coordinator activity: \(ownerPendingCount) \(noun) your attention. \(summary24h.headline)"
    }

    /// Filter digest details by window, optional product, and disposition pill,
    /// preserving engine newest-first order.
    static func filteredEvents(
        from details: [GatekeeperEventDetail],
        window: GatekeeperTimeWindow,
        productID: String? = nil,
        filter: GatekeeperDigestFilter = .all,
        now: Date
    ) -> [GatekeeperEventDetail] {
        details.filter { detail in
            let event = detail.event
            if let productID, event.productID != productID { return false }
            guard window.includes(event: event, now: now) else { return false }
            return filter.matches(event)
        }
    }
}

/// Structured view of the worker's verbatim input (`original_payload_json`)
/// for before/after inspection.
struct GatekeeperWorkerInputPresentation: Equatable, Sendable {
    let headline: String
    let explanation: String?
    let runSummary: String?
    let requestedEffort: String?
    let rawFallback: String?

    static func parse(payloadJSON: String, triggerKind: GatekeeperTriggerKind) -> GatekeeperWorkerInputPresentation {
        let trimmed = payloadJSON.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let data = trimmed.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return GatekeeperWorkerInputPresentation(
                headline: trimmed.isEmpty ? "No worker payload recorded." : trimmed,
                explanation: nil,
                runSummary: nil,
                requestedEffort: nil,
                rawFallback: trimmed.isEmpty ? nil : trimmed
            )
        }

        // Proposal-sourced operator_question / unparkable_question:
        // RunDoneProposalPayload { outcome, summary, question: { text, explanation, answer_type } }
        if let questionDict = object["question"] as? [String: Any] {
            let text = nonEmpty(questionDict["text"] as? String)
            let explanation = nonEmpty(questionDict["explanation"] as? String)
            let summary = nonEmpty(object["summary"] as? String)
            return GatekeeperWorkerInputPresentation(
                headline: text ?? summary ?? triggerKind.displayLabel,
                explanation: explanation,
                runSummary: summary,
                requestedEffort: nil,
                rawFallback: nil
            )
        }

        // Flat question snapshot { text, explanation, run_summary? }
        if let text = nonEmpty(object["text"] as? String) {
            return GatekeeperWorkerInputPresentation(
                headline: text,
                explanation: nonEmpty(object["explanation"] as? String),
                runSummary: nonEmpty(object["run_summary"] as? String) ?? nonEmpty(object["summary"] as? String),
                requestedEffort: nil,
                rawFallback: nil
            )
        }

        // declared_blocked: { execution_id, diagnostic }
        if let diagnostic = nonEmpty(object["diagnostic"] as? String) {
            return GatekeeperWorkerInputPresentation(
                headline: "Worker declared blocked",
                explanation: diagnostic,
                runSummary: nil,
                requestedEffort: nil,
                rawFallback: nil
            )
        }

        // effort_escalation: { requested_level, reason }
        if let requestedLevel = nonEmpty(object["requested_level"] as? String) {
            return GatekeeperWorkerInputPresentation(
                headline: "Requested effort escalation to \(requestedLevel)",
                explanation: nonEmpty(object["reason"] as? String),
                runSummary: nil,
                requestedEffort: requestedLevel,
                rawFallback: nil
            )
        }

        // live_blocked: { reason }
        if let reason = nonEmpty(object["reason"] as? String) {
            return GatekeeperWorkerInputPresentation(
                headline: triggerKind == .liveBlocked ? "Worker reported a live blocker" : triggerKind.displayLabel,
                explanation: reason,
                runSummary: nil,
                requestedEffort: nil,
                rawFallback: nil
            )
        }

        // Generic summary fallback
        if let summary = nonEmpty(object["summary"] as? String) {
            return GatekeeperWorkerInputPresentation(
                headline: summary,
                explanation: nil,
                runSummary: nil,
                requestedEffort: nil,
                rawFallback: nil
            )
        }

        return GatekeeperWorkerInputPresentation(
            headline: triggerKind.displayLabel,
            explanation: nil,
            runSummary: nil,
            requestedEffort: nil,
            rawFallback: prettyPrintedJSON(object) ?? trimmed
        )
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let value else { return nil }
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private static func prettyPrintedJSON(_ object: [String: Any]) -> String? {
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys]) else {
            return nil
        }
        return String(data: data, encoding: .utf8)
    }
}

/// Snapshot of a dependency edge and its dependent's gating state before or
/// after an audited coordinator edge change.
struct GatekeeperDependencyEdgeState: Equatable, Sendable {
    let edgePresent: Bool
    let dependentStatus: String?
    let dependentBlockedReason: String?

    var displayText: String {
        let edge = edgePresent ? "edge present" : "edge absent"
        guard let status = dependentStatus, !status.isEmpty else {
            return edge
        }
        let formattedStatus = status.replacingOccurrences(of: "_", with: " ")
        if let blockedReason = dependentBlockedReason, !blockedReason.isEmpty {
            let formattedReason = blockedReason.replacingOccurrences(of: "_", with: " ")
            return "\(edge) · dependent \(formattedStatus) (\(formattedReason))"
        }
        return "\(edge) · dependent \(formattedStatus)"
    }
}

/// Structured audit details for `add_dependency` and `remove_dependency`.
struct GatekeeperDependencyEdgeDetail: Equatable, Sendable {
    let dependentID: String?
    let prerequisiteID: String?
    let reason: String?
    let before: GatekeeperDependencyEdgeState?
    let after: GatekeeperDependencyEdgeState?
}

/// Structured view of one recorded `GatekeeperAction`'s `detail_json` for the
/// expanded coordinator-actions list and before/after diff.
struct GatekeeperActionDetailPresentation: Equatable, Sendable {
    let chipLabel: String
    let systemImage: String
    let summaryText: String?
    let rewrittenQuestionText: String?
    let rewrittenExplanation: String?
    var dependencyEdge: GatekeeperDependencyEdgeDetail? = nil

    static func parse(action: GatekeeperAction) -> GatekeeperActionDetailPresentation {
        let chipLabel = action.actionKind.chipLabel
        let systemImage = action.actionKind.systemImage

        guard let data = action.detailJSON.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: nil,
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        }

        // Structured outcomes already present the raw summary; resolution-specific
        // feedback, descriptions, and answers still belong in the inspector.
        let rawSummary = GatekeeperOutcomePresentation.hasStructuredOutcome(in: action.detailJSON)
            ? nil : nonEmpty(object["summary"] as? String)

        // Resolution actions carry `resolution: { outcome, ... }`.
        if let resolution = object["resolution"] as? [String: Any] {
            let outcome = resolution["outcome"] as? String
            switch outcome {
            case "forward":
                return GatekeeperActionDetailPresentation(
                    chipLabel: chipLabel,
                    systemImage: systemImage,
                    summaryText: rawSummary,
                    rewrittenQuestionText: nonEmpty(resolution["text"] as? String),
                    rewrittenExplanation: nonEmpty(resolution["explanation"] as? String)
                )
            case "raise_card":
                let question = resolution["question"] as? [String: Any]
                return GatekeeperActionDetailPresentation(
                    chipLabel: chipLabel,
                    systemImage: systemImage,
                    summaryText: rawSummary,
                    rewrittenQuestionText: nonEmpty(question?["text"] as? String),
                    rewrittenExplanation: nonEmpty(question?["explanation"] as? String)
                )
            case "push_back":
                return GatekeeperActionDetailPresentation(
                    chipLabel: chipLabel,
                    systemImage: systemImage,
                    summaryText: nonEmpty(resolution["feedback"] as? String) ?? rawSummary,
                    rewrittenQuestionText: nil,
                    rewrittenExplanation: nil
                )
            case "re_brief":
                return GatekeeperActionDetailPresentation(
                    chipLabel: chipLabel,
                    systemImage: systemImage,
                    summaryText: nonEmpty(resolution["description"] as? String) ?? rawSummary,
                    rewrittenQuestionText: nil,
                    rewrittenExplanation: nil
                )
            case "answer":
                let answerText = describeAnswer(resolution["answer"])
                let combined = [answerText, rawSummary].compactMap { $0 }.joined(separator: " — ")
                return GatekeeperActionDetailPresentation(
                    chipLabel: chipLabel,
                    systemImage: systemImage,
                    summaryText: combined.isEmpty ? nil : combined,
                    rewrittenQuestionText: nil,
                    rewrittenExplanation: nil
                )
            default:
                break
            }
        }

        switch action.actionKind {
        case .updateBrief:
            let patch = object["patch"] as? [String: Any]
            let title = nonEmpty(patch?["name"] as? String)
            let desc = nonEmpty(patch?["description"] as? String)
            let summary = [title.map { "Title: \($0)" }, desc].compactMap { $0 }.joined(separator: "\n")
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: summary.isEmpty ? nil : summary,
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        case .updateEffort:
            let patch = object["patch"] as? [String: Any]
            let level = nonEmpty(patch?["effort_level"] as? String)
            let priority = nonEmpty(patch?["priority"] as? String)
            let summary = [
                level.map { "Set effort to \($0)" },
                priority.map { "Set priority to \($0)" },
            ].compactMap { $0 }.joined(separator: "\n")
            let label = level == nil && priority != nil ? "Updated priority" : chipLabel
            return GatekeeperActionDetailPresentation(
                chipLabel: label,
                systemImage: systemImage,
                summaryText: summary.isEmpty ? nil : summary,
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        case .createPrerequisite, .createFollowup, .createRevision, .fileBossBug, .linkBossBug:
            let input = object["input"] as? [String: Any]
            let name = nonEmpty(input?["name"] as? String) ?? nonEmpty(object["name"] as? String)
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: name,
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        case .addDependency:
            let input = object["input"] as? [String: Any]
            let dep = nonEmpty(object["dependent"] as? String)
                ?? nonEmpty(input?["dependent"] as? String)
                ?? nonEmpty(action.targetID)
            let prereq = nonEmpty(object["prerequisite"] as? String)
                ?? nonEmpty(input?["prerequisite"] as? String)
            let reason = nonEmpty(object["reason"] as? String) ?? nonEmpty(input?["reason"] as? String)
            let edge = GatekeeperDependencyEdgeDetail(
                dependentID: dep,
                prerequisiteID: prereq,
                reason: reason,
                before: parseEdgeState(object["before"]),
                after: parseEdgeState(object["after"])
            )
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: prereq.map { "Depends on \($0)" },
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil,
                dependencyEdge: edge
            )
        case .removeDependency:
            let input = object["input"] as? [String: Any]
            let dep = nonEmpty(object["dependent"] as? String)
                ?? nonEmpty(input?["dependent"] as? String)
                ?? nonEmpty(action.targetID)
            let prereq = nonEmpty(object["prerequisite"] as? String)
                ?? nonEmpty(input?["prerequisite"] as? String)
            let reason = nonEmpty(object["reason"] as? String) ?? nonEmpty(input?["reason"] as? String)
            let edge = GatekeeperDependencyEdgeDetail(
                dependentID: dep,
                prerequisiteID: prereq,
                reason: reason,
                before: parseEdgeState(object["before"]),
                after: parseEdgeState(object["after"])
            )
            let summary: String?
            if let dep, let prereq {
                if let reason {
                    summary = "Removed \(dep) blocked by \(prereq) (\(reason))"
                } else {
                    summary = "Removed \(dep) blocked by \(prereq)"
                }
            } else {
                summary = reason
            }
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: summary,
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil,
                dependencyEdge: edge
            )
        case .probeLiveWorker:
            let attempt = object["attempt"] as? [String: Any]
            let text = nonEmpty(attempt?["text"] as? String) ?? nonEmpty(object["text"] as? String)
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: text,
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        case .writeNotes:
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: nonEmpty(object["body"] as? String),
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        default:
            return GatekeeperActionDetailPresentation(
                chipLabel: chipLabel,
                systemImage: systemImage,
                summaryText: rawSummary ?? nonEmpty(object["reason"] as? String),
                rewrittenQuestionText: nil,
                rewrittenExplanation: nil
            )
        }
    }

    private static func parseEdgeState(_ raw: Any?) -> GatekeeperDependencyEdgeState? {
        guard let dict = raw as? [String: Any],
              let edgePresent = dict["edge_present"] as? Bool
        else { return nil }
        return GatekeeperDependencyEdgeState(
            edgePresent: edgePresent,
            dependentStatus: nonEmpty(dict["dependent_status"] as? String),
            dependentBlockedReason: nonEmpty(dict["dependent_blocked_reason"] as? String)
        )
    }

    private static func describeAnswer(_ raw: Any?) -> String? {
        guard let dict = raw as? [String: Any] else { return nil }
        if let value = dict["value"] as? Bool {
            return "Answered: \(value ? "Yes" : "No")"
        }
        if let value = nonEmpty(dict["value"] as? String) {
            return "Answered: \(value)"
        }
        return nil
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let value else { return nil }
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}

/// Structured outcomes live in the resolution audit; legacy summary text is untouched.
struct GatekeeperOutcomePresentation {
    struct Section: Equatable {
        let label: String
        let text: String
    }

    private struct Outcome: Decodable {
        let situation: String
        let decision: String
        let reason: String
        let actions: [String]
    }

    private struct Resolution: Decodable {
        let outcome: Outcome
    }

    static func sections(_ summary: String, actionDetails: [String] = []) -> [Section] {
        let outcome = actionDetails.reversed().compactMap { decodeOutcome(from: $0) }.first
        guard let outcome else {
            return [Section(label: "", text: summary)]
        }
        return [
            Section(label: "Situation", text: outcome.situation),
            Section(label: "Decision and reason", text: outcome.decision + "\n\n" + outcome.reason),
            Section(label: "Actions", text: outcome.actions.map { "- " + $0 }.joined(separator: "\n")),
        ]
    }

    /// True when an action carries the structured outcome. The inspector uses
    /// this to avoid repeating the legacy summary text beside the same outcome.
    static func hasStructuredOutcome(in actionDetail: String) -> Bool {
        decodeOutcome(from: actionDetail) != nil
    }

    private static func decodeOutcome(from actionDetail: String) -> Outcome? {
        guard let data = actionDetail.data(using: .utf8) else { return nil }
        return (try? JSONDecoder().decode(Resolution.self, from: data))?.outcome
    }
}
