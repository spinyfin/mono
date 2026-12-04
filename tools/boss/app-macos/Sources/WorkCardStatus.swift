import Foundation
import os

/// Logs PR cards whose Merge status popover falls back to `"Review state unknown"`
/// because neither an AI review signal nor a GitHub branch-protection review
/// state is present on the card.
enum MergePopoverDiagnostics {
    private static let log = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "merge-popover")

    struct UnknownReviewRecord: Equatable, Sendable {
        let taskID: String
        let prURL: String
        let status: String
        let aiReviewState: String?
        let reviewRequiredState: String?
    }

    private struct Key: Hashable, Sendable {
        let taskID: String
        let prURL: String
    }

    private static let reportedKeys = OSAllocatedUnfairLock(initialState: Set<Key>())
    private static let observer = OSAllocatedUnfairLock<(@Sendable (UnknownReviewRecord) -> Void)?>(initialState: nil)

    static func setObserverForTesting(_ handler: (@Sendable (UnknownReviewRecord) -> Void)?) {
        observer.withLock { $0 = handler }
    }

    static func resetForTesting() {
        reportedKeys.withLock { $0.removeAll() }
    }

    static func reportUnknownReviewState(task: WorkTask, pr: URL) {
        let isFirstReport = reportedKeys.withLock { keys in
            if keys.count >= 2048 { keys.removeAll() }
            return keys.insert(Key(taskID: task.id, prURL: pr.absoluteString)).inserted
        }
        guard isFirstReport else { return }
        let record = UnknownReviewRecord(
            taskID: task.id,
            prURL: pr.absoluteString,
            status: task.status,
            aiReviewState: task.aiReviewState,
            reviewRequiredState: task.reviewRequiredState
        )
        observer.withLock { $0 }?(record)
        log.notice(
            """
            Merge popover review state unknown: no AI or GitHub review signal on card \
            id=\(task.id, privacy: .public) \
            pr=\(pr.absoluteString, privacy: .public) \
            status=\(task.status, privacy: .public) \
            ai_review_state=\(task.aiReviewState ?? "nil", privacy: .public) \
            review_required_state=\(task.reviewRequiredState ?? "nil", privacy: .public)
            """
        )
    }
}

/// Logs PR cards whose Revision status popover encounters a blocked revision
/// with no engine-reported block reason.
enum RevisionPopoverDiagnostics {
    private static let log = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "revision-popover")

    struct UnknownRevisionBlockRecord: Equatable, Sendable {
        let taskID: String
        let prURL: String?
        let status: String
        let inRevisionBlockedOnly: Bool
        let hasEngineSummary: Bool
    }

    private struct Key: Hashable, Sendable {
        let taskID: String
        let prURL: String
    }

    private static let reportedKeys = OSAllocatedUnfairLock(initialState: Set<Key>())
    private static let observer = OSAllocatedUnfairLock<(@Sendable (UnknownRevisionBlockRecord) -> Void)?>(initialState: nil)

    static func setObserverForTesting(_ handler: (@Sendable (UnknownRevisionBlockRecord) -> Void)?) {
        observer.withLock { $0 = handler }
    }

    static func resetForTesting() {
        reportedKeys.withLock { $0.removeAll() }
    }

    static func reportUnknownRevisionBlock(task: WorkTask, pr: URL?, hasEngineSummary: Bool) {
        let key = Key(taskID: task.id, prURL: pr?.absoluteString ?? "")
        let isFirstReport = reportedKeys.withLock { keys in
            if keys.count >= 2048 { keys.removeAll() }
            return keys.insert(key).inserted
        }
        guard isFirstReport else { return }
        let record = UnknownRevisionBlockRecord(
            taskID: task.id,
            prURL: pr?.absoluteString,
            status: task.status,
            inRevisionBlockedOnly: task.inRevisionBlockedOnly,
            hasEngineSummary: hasEngineSummary
        )
        observer.withLock { $0 }?(record)
        log.notice(
            """
            Revision popover block reason unknown: \
            id=\(task.id, privacy: .public) \
            pr=\(pr?.absoluteString ?? "nil", privacy: .public) \
            status=\(task.status, privacy: .public) \
            has_engine_summary=\(hasEngineSummary, privacy: .public)
            """
        )
    }
}

/// The five positions never move. Unknown/missing evidence is neutral, not success.
struct WorkCardStatus: Equatable, Identifiable {
    enum Kind: String, CaseIterable { case ci, aiReview, merge, worker, revision }
    enum Tone { case good, progress, pending, attention, neutral }

    let id: Kind
    var tone: Tone
    let symbol: String
    var summary: String
    var popoverTitle: String? = nil
    var iconDescription: String? = nil
    var iconLabel: String { iconDescription ?? summary }
    var workerRunID: String? = nil
    var workerCheck: LiveWorkerStateStore.CheckState? = nil
    var workItemID: String? = nil
    var prCheck: LiveWorkerStateStore.CheckState? = nil
    var position: Int? = nil
    var detail: String = ""
    var findingSummary: String? = nil
    var findingDetails: [String] = []
    var link: URL? = nil
    struct BuildLink: Equatable { let name: String; let url: URL }
    struct CheckItem: Equatable, Identifiable {
        enum State: String, Equatable { case passed, failed, pending }
        var id: String { "\(name):\(state.rawValue):\(url?.absoluteString ?? "")" }
        let name: String
        let state: State
        let statusLabel: String
        let url: URL?
    }
    struct DistinctBlockerLine: Equatable {
        let tone: Tone
        let symbol: String
        let text: String
        var builds: [BuildLink] = []
    }
    var builds: [BuildLink] = []
    /// Concrete blocking PR links (e.g. a dependency PR a revision waits on).
    var blockerLinks: [BuildLink] = []
    var checks: [CheckItem] = []
    var footerNote: String? = nil
    var distinctBlocker: DistinctBlockerLine? = nil
    var linkTitle: String = "Open pull request"
    var workerPersona: String? = nil

    private struct ResolvedReview {
        let status: WorkCardStatus
        let hasSignal: Bool
    }

    static func build(task: WorkTask, context: WorkCardSnapshotContext) -> [Self] {
        let pr = [task.prURL, task.revisionParentPrUrl].compactMap { raw -> URL? in
            guard let raw, let identity = parseGitHubPRURL(raw) else { return nil }
            return URL(string: "https://github.com/\(identity.org)/\(identity.repo)/pull/\(identity.number)")
        }.first
        let checks = ci(task, context: context, pr: pr)
        let aiReview = resolveReview(task, context: context, pr: pr)
        var merging = merge(task, context: context, pr: pr, aiReview: aiReview)
        if task.mergeQueueState != nil {
            merging.detail = [merging.detail, checks.summary, checks.detail]
                .filter { !$0.isEmpty }
                .joined(separator: "\n")
            merging.builds = checks.builds
        }
        return [checks, aiReview.status, merging, worker(context), revision(task, context: context, pr: pr)]
    }

    private struct CiRepairPresentation {
        let exhausted: Bool
        let repairing: Bool
        let stopped: Bool
    }

    private static func resolveCiRepair(_ task: WorkTask, context: WorkCardSnapshotContext) -> CiRepairPresentation {
        let exhausted = context.ciFailureBadge?.state == .exhausted || task.blockedReason == "ci_failure_exhausted"
            || ["ci_transient_exhausted", "ci_fix_exhausted"].contains(task.reviewBlockedCategory ?? "")
        let ciFixRevisionRunning = task.hasInProgressCiFixRevision
        let repairEnded = ["failed", "abandoned"].contains(context.ciRepairStatus ?? "")
        // Exhausted budgets always win; only a non-blocked CI-fix revision whose
        // structured target matches the current failure counts as repairing.
        let repairing = !exhausted && (ciFixRevisionRunning || (!repairEnded && (context.ciFailureBadge?.state == .inFlight || task.blockedReason == "ci_failure"
            || ["ci_transient_retrying", "ci_fix_revision_live"].contains(task.reviewBlockedCategory ?? ""))))
        let stopped = !repairing && !exhausted && repairEnded
        return CiRepairPresentation(exhausted: exhausted, repairing: repairing, stopped: stopped)
    }

    private struct ParsedCheckDetail {
        var headChecks: [CheckItem] = []
        var headBuilds: [BuildLink] = []
        var headLines: [String] = []
        var queueBuilds: [BuildLink] = []
        var queueLines: [String] = []
        var prHeadCiState: String? = nil
    }

    private static func parseCheckDetail(_ raw: String?) -> ParsedCheckDetail {
        guard let data = raw?.data(using: .utf8),
              let entries = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
            return ParsedCheckDetail()
        }
        var out = ParsedCheckDetail()
        for entry in entries {
            let validURL: URL? = (entry["target_url"] as? String).flatMap { rawURL in
                guard let url = URL(string: rawURL), ["https", "http"].contains(url.scheme) else { return nil }
                return url
            }
            if (entry["surface"] as? String) == "merge_queue" {
                if let headState = entry["pr_head_ci_state"] as? String, !headState.isEmpty {
                    out.prHeadCiState = headState
                }
                if let url = validURL {
                    out.queueBuilds.append(BuildLink(name: entry["name"] as? String ?? "Merge queue build", url: url))
                }
                if let name = entry["name"] as? String {
                    out.queueLines.append((entry["conclusion"] as? String).map { "\(name): \($0)" } ?? name)
                }
                continue
            }
            guard let name = entry["name"] as? String, !name.isEmpty else { continue }
            if let url = validURL {
                out.headBuilds.append(BuildLink(name: name, url: url))
            }
            let conclusion = (entry["conclusion"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let state: CheckItem.State
            let statusLabel: String
            if let explicitState = entry["state"] as? String {
                switch explicitState {
                case "passed":
                    state = .passed
                    statusLabel = entry["status_label"] as? String ?? "passed"
                case "failed":
                    state = .failed
                    statusLabel = entry["status_label"] as? String ?? "failed"
                default:
                    state = .pending
                    statusLabel = entry["status_label"] as? String ?? "running"
                }
            } else if let conclusion, !conclusion.isEmpty {
                let upper = conclusion.uppercased()
                if ["SUCCESS", "NEUTRAL", "SKIPPED"].contains(upper) {
                    state = .passed
                    statusLabel = upper == "SUCCESS" ? "passed" : conclusion.lowercased()
                } else {
                    state = .failed
                    statusLabel = upper == "FAILURE" ? "failed" : conclusion.lowercased()
                }
            } else {
                state = .pending
                statusLabel = "running"
            }
            out.headChecks.append(CheckItem(name: name, state: state, statusLabel: statusLabel, url: validURL))
            if let conclusion, !conclusion.isEmpty {
                out.headLines.append("\(name): \(conclusion)")
            } else if let explicitState = entry["state"] as? String {
                out.headLines.append("\(name): \(entry["status_label"] as? String ?? explicitState)")
            } else {
                out.headLines.append(name)
            }
        }
        return out
    }

    private static func distinctCiCardBlocker(
        _ task: WorkTask,
        context: WorkCardSnapshotContext,
        queueBuilds: [BuildLink]
    ) -> DistinctBlockerLine? {
        let blocking = task.mergeBlockingState
        let resolving = blocking?.kind == MergeBlockingKind.resolvingConflict
            || task.mergeQueueState == "resolving_conflicts"
            || (context.column == .doing && task.status == "blocked" && task.blockedReason == "merge_conflict")
        if blocking?.kind == MergeBlockingKind.queueRejectedCi {
            let repair = resolveCiRepair(task, context: context)
            let suffix = repair.repairing ? " (repair in progress)"
                : repair.stopped ? " (automatic repair stopped)"
                : repair.exhausted ? " (automatic repair exhausted)"
                : ""
            return DistinctBlockerLine(
                tone: repair.repairing ? .pending : .attention,
                symbol: "nosign",
                text: "Merge queue: rejected due to failing merge-group checks\(suffix)",
                builds: queueBuilds
            )
        }
        if resolving {
            return DistinctBlockerLine(
                tone: .progress,
                symbol: "arrow.triangle.branch",
                text: "Merge conflict: resolving conflicts with base branch"
            )
        }
        if PrMergeability.isConflicting(task.prMergeableState)
            || blocking.map({ MergeBlockingKind.conveysConflict($0.kind) }) == true {
            let deferred = task.conflictResolutionDeferred && task.blockedReason != "merge_conflict"
            let text = blocking?.kind == MergeBlockingKind.queueRejectedConflict
                ? "Merge queue: rejected due to merge conflict with base branch"
                : deferred
                    ? "Merge conflict: conflicts with base branch (resolves when merge is requested)"
                    : "Merge conflict: pull request conflicts with base branch"
            return DistinctBlockerLine(
                tone: deferred ? .pending : .attention,
                symbol: deferred ? "arrow.triangle.branch" : "exclamationmark.triangle.fill",
                text: text
            )
        }
        if blocking?.kind == MergeBlockingKind.queueRejected {
            return DistinctBlockerLine(
                tone: .attention,
                symbol: "nosign",
                text: "Merge queue: " + (blocking?.statusLine ?? "request rejected")
            )
        }
        return nil
    }

    private static func ci(_ task: WorkTask, context: WorkCardSnapshotContext, pr: URL?) -> Self {
        var result = Self(id: .ci, tone: .neutral, symbol: "checkmark.circle", summary: "CI: no run reported")
        let parsed = parseCheckDetail(task.ciRequiredDetail)
        let effectiveState = parsed.prHeadCiState ?? task.ciRequiredState
        if pr != nil {
            switch effectiveState {
            case "success":
                result = Self(id: .ci, tone: .good, symbol: "checkmark.circle.fill", summary: "CI: all required checks passed")
            case "fail":
                let repair = resolveCiRepair(task, context: context)
                let needsAttention = repair.exhausted || repair.stopped
                result = Self(
                    id: .ci,
                    tone: needsAttention ? .attention : .pending,
                    symbol: "xmark.circle.fill",
                    summary: repair.repairing ? "CI: failed, repair in progress"
                        : repair.stopped ? "CI: failed, automatic repair stopped"
                        : repair.exhausted ? "CI: failed, automatic repair exhausted"
                        : "CI: failed, repair eligibility unknown; awaiting diagnosis"
                )
            case "in_progress":
                result = Self(id: .ci, tone: .progress, symbol: "clock", summary: "CI: checks running")
            default:
                break
            }
            result.workItemID = task.id
            result.prCheck = context.prCheck
            result.link = pr?.appendingPathComponent("checks")
            result.linkTitle = "Open checks and builds"
            result.distinctBlocker = distinctCiCardBlocker(task, context: context, queueBuilds: parsed.queueBuilds)
        }
        result.checks = parsed.headChecks
        result.builds = parsed.headBuilds
        var detailLines = parsed.headLines
        if context.showsCIAutoFixedBadge && context.ciFailureBadge == nil && effectiveState != "fail" {
            result.footerNote = "CI was automatically fixed."
            detailLines.append("CI was automatically fixed.")
        }
        result.detail = detailLines.joined(separator: "\n")
        return result
    }

    private static func finishedRevisionSummary(task: WorkTask, context: WorkCardSnapshotContext) -> String? {
        guard !task.hasInProgressRevision else { return nil }
        let finished = context.inReviewRevisions.filter { $0.blockedReason == nil }
        guard !finished.isEmpty else { return nil }
        return finished.map { $0.revisionSeq.map { "R\($0)" } ?? "revision" }.joined(separator: ", ")
    }

    /// Engine wait codes that explain why an unreviewed or queued PR's AI review
    /// has not started or finished yet. This list controls the review surfaces.
    /// Rendered from the engine's `dispatchWaitLabel` so card line, AI review
    /// popover, and Merge popover carry the same specific reason.
    private static let reviewWaitReasons: Set<String> = [
        "review_reservation",
        "driver_quota",
        "provider_rate_limit",
        "focus_mode",
        "dispatch_paused",
        "review_batch",
        "unclassified",
    ]

    private static func reviewWaitStatus(
        runtime: WorkTaskRuntime?,
        lastReviewedShort: String?
    ) -> (tone: Tone, symbol: String, summary: String, extraDetail: [String])? {
        guard let reason = runtime?.dispatchWaitReason?.trimmingCharacters(in: .whitespacesAndNewlines),
              reviewWaitReasons.contains(reason),
              let label = runtime?.dispatchWaitLabel?.trimmingCharacters(in: .whitespacesAndNewlines),
              !label.isEmpty
        else { return nil }
        var extra: [String] = []
        if let sha = lastReviewedShort {
            extra.append("Last reviewed older head \(sha); current head not reviewed.")
        }
        if reason == "unclassified" {
            extra.insert(label, at: 0)
            return (.pending, "exclamationmark.shield", "AI review: reason unknown", extra)
        }
        let tone: Tone = ["review_reservation", "review_batch"].contains(reason) ? .progress : .pending
        return (tone, "clock", "AI review: \(label)", extra)
    }

    private static func resolveReview(_ task: WorkTask, context: WorkCardSnapshotContext, pr: URL?) -> ResolvedReview {
        var result = Self(id: .aiReview, tone: .neutral, symbol: "checkmark.shield", summary: "AI review: not started")
        var hasSignal = false
        var waitDetailLines: [String] = []
        let lastReviewedShort = task.lastReviewedSha.flatMap { raw -> String? in
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : String(trimmed.prefix(7))
        }
        let finishedRevisions = finishedRevisionSummary(task: task, context: context)
        let waitOverride = reviewWaitStatus(runtime: context.runtime, lastReviewedShort: lastReviewedShort)
        if pr != nil {
            switch task.aiReviewState {
            case "reviewed_all_clear", "reviewed_clean_pending":
                hasSignal = true
                // Clean describes review alone, independent of CI, mergeability and revisions.
                let summary = finishedRevisions.map { "AI review: current head is clean (addressed by \($0))" }
                    ?? "AI review: current head is clean"
                result = Self(id: .aiReview, tone: .good, symbol: "checkmark.shield.fill", summary: summary)
            case "reviewed_with_findings":
                hasSignal = true
                let summary: String
                if let finishedRevisions {
                    let base = task.aiReviewBadge.flatMap { $0.label.isEmpty ? nil : $0.label } ?? "AI review: findings"
                    summary = "\(base), addressed by \(finishedRevisions)"
                } else {
                    summary = "AI review: findings, automatic revision flow"
                }
                result = Self(id: .aiReview, tone: .pending, symbol: "exclamationmark.shield.fill", summary: summary)
            case "reviewing":
                hasSignal = true
                result = Self(id: .aiReview, tone: .progress, symbol: "brain", summary: "AI review: running")
            case "review_queued":
                hasSignal = true
                if let wait = waitOverride {
                    result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                    waitDetailLines = wait.extraDetail
                } else {
                    result = Self(id: .aiReview, tone: .progress, symbol: "clock", summary: "AI review: queued")
                }
            case "stale":
                hasSignal = true
                if let wait = waitOverride {
                    result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                    waitDetailLines = wait.extraDetail
                } else {
                    result.summary = lastReviewedShort
                        .map { "AI review: stale (older head \($0), current head not reviewed)" }
                        ?? "AI review: stale (older head, current head not reviewed)"
                }
            case "review_not_required":
                hasSignal = true
                if !task.hasInProgressRevision, task.aiReviewBadge?.label == "Findings addressed" {
                    result.summary = finishedRevisions.map { "AI review: findings addressed by \($0)" }
                        ?? "AI review: findings addressed"
                } else if let sha = lastReviewedShort {
                    result.summary = "AI review: none scheduled on current head (last reviewed \(sha))"
                } else {
                    result.summary = "AI review: none scheduled"
                }
            case "not_reviewed":
                hasSignal = true
                switch task.reviewBlockedCategory {
                case "review_gave_up", "review_unreviewed_after_reap":
                    result = Self(id: .aiReview, tone: .attention, symbol: "exclamationmark.shield.fill",
                                  summary: "AI review: failed without a verdict; needs attention")
                case "review_readmission_pending":
                    result = Self(id: .aiReview, tone: .progress, symbol: "clock",
                                  summary: "AI review: replacement pending")
                default:
                    if let wait = waitOverride {
                        result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                        waitDetailLines = wait.extraDetail
                    } else if !task.hasInProgressRevision, task.aiReviewBadge?.label == "Findings addressed" {
                        result.summary = finishedRevisions.map { "AI review: findings addressed by \($0)" }
                            ?? "AI review: findings addressed"
                    } else if let sha = lastReviewedShort {
                        result.summary = "AI review: stale (older head \(sha), current head not reviewed)"
                    } else {
                        result.summary = "AI review: current head not reviewed"
                    }
                }
            default:
                switch task.reviewBlockedCategory {
                case "review_gave_up", "review_unreviewed_after_reap":
                    hasSignal = true
                    result = Self(id: .aiReview, tone: .attention, symbol: "exclamationmark.shield.fill",
                                  summary: "AI review: failed without a verdict; needs attention")
                case "review_readmission_pending":
                    hasSignal = true
                    result = Self(id: .aiReview, tone: .progress, symbol: "clock",
                                  summary: "AI review: replacement pending")
                default:
                    if task.aiReviewing {
                        hasSignal = true
                        result = Self(id: .aiReview, tone: .progress, symbol: "brain", summary: "AI review: running")
                    } else if let wait = waitOverride {
                        hasSignal = true
                        result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                        waitDetailLines = wait.extraDetail
                    } else if let sha = lastReviewedShort, task.aiReviewState == nil {
                        hasSignal = true
                        result.summary = "AI review: stale (older head \(sha), current head not reviewed)"
                    }
                }
            }
        }
        // The wire carries prose on `aiReviewBadge`, not a numeric finding-count field;
        // tone and freshness come strictly from `aiReviewState` and `lastReviewedSha`.
        var detailLines = (waitDetailLines + [task.reviewBlockedReason, task.aiReviewBadge?.tooltip].compactMap { $0 })
            .filter { !$0.isEmpty && $0 != result.summary }
        if task.aiReviewState == "reviewed_with_findings" {
            detailLines.append("Finding count is not supplied by the engine.")
        }
        result.detail = detailLines.joined(separator: "\n")
        result.link = pr
        return ResolvedReview(status: result, hasSignal: hasSignal)
    }

    private struct RequestedMergeReadiness {
        let summary: String
        var detail: String? = nil
        var iconDescription: String? = nil
        var tone: Tone = .progress
    }

    private static func reviewStartHoldLabel(task: WorkTask, context: WorkCardSnapshotContext) -> String? {
        guard task.aiReviewState != "reviewing", !task.aiReviewing else { return nil }
        guard let reason = context.runtime?.dispatchWaitReason?.trimmingCharacters(in: .whitespacesAndNewlines),
              !reason.isEmpty,
              !["review_batch", "review_complete", "awaiting_merge", "conflict_deferred",
                "human_review", "revision_pending", "unclassified"].contains(reason),
              let label = context.runtime?.dispatchWaitLabel?.trimmingCharacters(in: .whitespacesAndNewlines),
              !label.isEmpty
        else { return nil }
        return label
    }

    private static func isWaitingForCurrentHeadAIReview(_ task: WorkTask) -> Bool {
        switch task.aiReviewState {
        case "reviewing", "review_queued", "stale":
            return true
        case "not_reviewed":
            return !(!task.hasInProgressRevision && task.aiReviewBadge?.label == "Findings addressed")
        case nil:
            if task.aiReviewing || task.reviewBlockedCategory == "review_readmission_pending" {
                return true
            }
            let lastReviewed = task.lastReviewedSha?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            return !lastReviewed.isEmpty
        default:
            return false
        }
    }

    private static func requestedMergeReadiness(task: WorkTask, context: WorkCardSnapshotContext) -> RequestedMergeReadiness {
        let ciFailed = task.mergeBlockingState?.kind == MergeBlockingKind.queueRejectedCi
            || task.ciRequiredState == "fail"
            || task.blockedReason == "ci_failure"
            || task.blockedReason == "ci_failure_exhausted"
        if ciFailed {
            let exhausted = context.ciFailureBadge?.state == .exhausted || task.blockedReason == "ci_failure_exhausted"
                || ["ci_transient_exhausted", "ci_fix_exhausted"].contains(task.reviewBlockedCategory ?? "")
            let repairEnded = ["failed", "abandoned"].contains(context.ciRepairStatus ?? "")
            let repairing = !exhausted && (task.hasInProgressCiFixRevision || (!repairEnded && (
                context.ciFailureBadge?.state == .inFlight || task.blockedReason == "ci_failure"
                || ["ci_transient_retrying", "ci_fix_revision_live"].contains(task.reviewBlockedCategory ?? "")
            )))
            return RequestedMergeReadiness(
                summary: repairing ? "Merge: waiting for CI repair" : "Merge: waiting for failing checks"
            )
        }
        if task.hasInProgressRevision {
            return RequestedMergeReadiness(
                summary: task.inRevisionBlockedOnly ? "Merge: waiting for blocked revision" : "Merge: waiting for revision"
            )
        }
        if ["review_gave_up", "review_unreviewed_after_reap"].contains(task.reviewBlockedCategory ?? "") {
            return RequestedMergeReadiness(summary: "Merge: AI review failed; needs attention")
        }
        if task.aiReviewState == "reviewed_with_findings" {
            return RequestedMergeReadiness(summary: "Merge: waiting for review findings")
        }
        if isWaitingForCurrentHeadAIReview(task) {
            let summary = "Merge: waiting for AI review of the current head"
            if let hold = reviewStartHoldLabel(task: task, context: context) {
                return RequestedMergeReadiness(
                    summary: summary,
                    detail: "Review not started: \(hold)",
                    iconDescription: "\(summary) — \(hold)"
                )
            }
            return RequestedMergeReadiness(summary: summary)
        }
        if task.ciRequiredState == "in_progress" {
            return RequestedMergeReadiness(summary: "Merge: waiting for required checks")
        }
        return RequestedMergeReadiness(summary: "Merge: requested, waiting for readiness")
    }

    private static func merge(_ task: WorkTask, context: WorkCardSnapshotContext, pr: URL?, aiReview: ResolvedReview) -> Self {
        let symbol = "arrow.triangle.branch"
        let queue = MergeQueueDetail.parse(task.mergeQueueDetail)
        let blocking = task.mergeBlockingState
        let resolving = blocking?.kind == MergeBlockingKind.resolvingConflict || task.mergeQueueState == "resolving_conflicts"
            || (context.column == .doing && task.status == "blocked" && task.blockedReason == "merge_conflict")
        var presentsEndedIntentReason = false
        var presentsQueueState = false
        var presentsBlockingStatusLine = false
        var readinessDetail: String? = nil
        var result = Self(id: .merge, tone: .neutral, symbol: symbol, summary: "Merge: not requested", link: pr)
        guard let pr else {
            result.summary = "Merge: no pull request"
            result.detail = "Merge has not been requested yet."
            return result
        }
        let queueStateLabel = queue?.isTrunk == true ? queue?.trunkBadgeText : queue?.displayState
        if let error = queue?.disarmError {
            result = Self(id: .merge, tone: .attention, symbol: "nosign", summary: "Merge: could not pause merging", detail: error)
        } else if queue?.state == "merged" {
            result = Self(id: .merge, tone: .good, symbol: symbol, summary: "Merge: merged")
            presentsQueueState = true
        } else if resolving {
            result = Self(id: .merge, tone: .progress, symbol: symbol, summary: "Merge: resolving conflicts")
        } else if task.conflictResolutionDeferred && task.blockedReason != "merge_conflict"
                    && (PrMergeability.isConflicting(task.prMergeableState)
                        || blocking.map { MergeBlockingKind.conveysConflict($0.kind) } == true) {
            result = Self(id: .merge, tone: .pending, symbol: symbol, summary: "Merge: conflicts resolve when merge is requested")
        } else if PrMergeability.isConflicting(task.prMergeableState)
                    || blocking.map({ MergeBlockingKind.conveysConflict($0.kind) }) == true {
            result = Self(id: .merge, tone: .attention, symbol: "exclamationmark.triangle.fill", summary: "Merge: conflict needs attention")
        } else if blocking?.kind == MergeBlockingKind.queueRejectedCi {
            let repair = resolveCiRepair(task, context: context)
            let summary: String
            if repair.repairing {
                summary = "Merge: merge queue rejected due to failing checks, repair in progress"
            } else if repair.stopped {
                summary = "Merge: merge queue rejected due to failing checks, automatic repair stopped"
            } else if repair.exhausted {
                summary = "Merge: merge queue rejected due to failing checks, automatic repair exhausted"
            } else {
                summary = "Merge: " + (blocking?.statusLine ?? "Merge queue rejected due to failing checks")
            }
            result = Self(id: .merge, tone: repair.repairing ? .pending : .attention, symbol: "nosign", summary: summary)
            presentsBlockingStatusLine = !repair.repairing && !repair.stopped && !repair.exhausted
        } else if blocking?.kind == MergeBlockingKind.queueRejected || blocking?.kind == MergeBlockingKind.mergeBlocked {
            let rawReason = blocking?.statusLine ?? "request rejected"
            let isMergeBlocked = blocking?.kind == MergeBlockingKind.mergeBlocked
            let isReviewGate = task.mergeIntent?.status == "needs_review"
                || rawReason.hasPrefix("Review before merging")
            let defaultHeadline = isMergeBlocked ? "Merge blocked" : "Merge: \(blocking?.badgeLabel ?? "request rejected")"
            let presentation = MergeGateFindingPresentation.parse(
                rawText: rawReason,
                isReviewGate: isReviewGate,
                defaultHeadline: defaultHeadline
            )
            let shortTooltip = presentation.summary.map { "\(presentation.headline) — \($0)" } ?? presentation.headline
            result = Self(id: .merge, tone: task.mergeIntent?.isActive == true ? .progress : .attention,
                          symbol: "nosign", summary: shortTooltip,
                          popoverTitle: presentation.headline,
                          findingSummary: presentation.summary,
                          findingDetails: presentation.details)
            presentsEndedIntentReason = isMergeBlocked
            presentsBlockingStatusLine = blocking?.kind == MergeBlockingKind.queueRejected
        } else if task.mergeQueueState == "queued" && queue?.isTrunkTerminal != true {
            let position = queue?.position.map { ", position \($0)" } ?? ""
            let waiting = queueStateLabel.map { ", \($0)" } ?? ""
            result = Self(id: .merge, tone: .progress, symbol: symbol,
                          summary: "Merge: in queue" + position + waiting, position: queue?.position)
            presentsQueueState = queueStateLabel != nil
        } else if (task.mergeQueueState == "auto_merge_enabled" || task.mergeIntent?.isActive == true) && queue?.isTrunkTerminal != true {
            let readiness = requestedMergeReadiness(task: task, context: context)
            result = Self(id: .merge, tone: readiness.tone, symbol: symbol,
                          summary: readiness.summary, iconDescription: readiness.iconDescription)
            readinessDetail = readiness.detail
        }
        if task.reviewRequiredState == "changes_requested" && result.tone != .good && result.tone != .attention {
            result.tone = task.hasInProgressRevision ? .pending : .attention
            result.summary = task.hasInProgressRevision ? "Merge: requested changes being revised" : "Merge: reviewer requested changes"
            result.iconDescription = nil
            readinessDetail = nil
            presentsQueueState = false
            presentsBlockingStatusLine = false
        }
        // Preserve every requested/ended intent and queue outcome. Only an
        // unrequested PR uses GitHub's structured conflict signal here.
        let unrequested = result.summary == "Merge: not requested" && task.mergeIntent == nil
            && task.mergeQueueState == nil && queue == nil && blocking == nil
        if unrequested {
            result.tone = task.prMergeableState == "mergeable" ? .good : .neutral
            result.summary = task.prMergeableState == "mergeable" ? "Merge: no conflicts" : "Merge: mergeability unknown"
        }
        // CI-caused rejection belongs to CI alone; an ended intent stays neutral.
        let dequeued = [MergeBlockingKind.queueRejected, MergeBlockingKind.queueRejectedCi, MergeBlockingKind.queueRejectedConflict].contains(blocking?.kind ?? "")
        // merge_blocked projects the ended intent reason used by the summary.
        // Compose its metadata here instead of adding two full explanations.
        let blockDetail: String? = if presentsEndedIntentReason {
            nil
        } else if let blocking, !(presentsBlockingStatusLine && blocking.tooltip == blocking.statusLine) {
            dequeued ? "Dequeued: " + blocking.tooltip : blocking.tooltip
        } else {
            nil
        }
        let intentDetail = presentsEndedIntentReason
            ? task.mergeIntent?.popoverDetailLines.joined(separator: "\n") : task.mergeIntent?.popoverText
        var detailLines: [String] = unrequested ? ["Merge has not been requested yet."] : []
        detailLines.append(contentsOf: [
            queue?.disarmError,
            blockDetail,
            queue?.statusLabel,
            presentsQueueState ? nil : queueStateLabel,
            readinessDetail,
            intentDetail,
        ].compactMap { $0 }.filter { !$0.isEmpty })
        if let enqueuedAt = queue?.enqueuedAt {
            detailLines.append("Queued at \(enqueuedAt)")
        }
        if blocking?.kind == MergeBlockingKind.queueRejectedCi {
            let parsed = parseCheckDetail(task.ciRequiredDetail)
            let effectiveCi = parsed.prHeadCiState ?? task.ciRequiredState
            if effectiveCi == "success" {
                detailLines.append("Current head checks passed on the pull request.")
            }
            if !parsed.queueLines.isEmpty {
                result.builds = parsed.queueBuilds
                detailLines.append(contentsOf: parsed.queueLines)
            } else if effectiveCi != "fail" {
                result.builds = parsed.headBuilds
                detailLines.append(contentsOf: parsed.headLines)
            }
        }
        if WorkBlockedBadge.conflictClearedVisible(forTask: task, cleared: context.showsConflictClearedBadge,
                                                   isResolvingConflicts: resolving) {
            detailLines.append("Conflict cleared automatically.")
        }
        let rawHumanReview = task.reviewRequiredState.flatMap {
            PrReviewIndicator(state: $0, detail: task.reviewRequiredDetail).knownTooltipText
        }
        let humanReview = (result.summary == "Merge: reviewer requested changes" && rawHumanReview == "Changes requested")
            ? nil : rawHumanReview
        if aiReview.hasSignal {
            detailLines.append(aiReview.status.summary)
            if let humanReview {
                detailLines.append(humanReview)
            }
        } else if let humanReview {
            detailLines.append(humanReview)
        } else if result.summary != "Merge: reviewer requested changes" {
            MergePopoverDiagnostics.reportUnknownReviewState(task: task, pr: pr)
            detailLines.append("Review state unknown")
        }
        result.detail = detailLines.joined(separator: "\n")
        result.link = pr
        return result
    }

    private static func worker(_ context: WorkCardSnapshotContext) -> Self {
        guard let live = context.liveState else {
            if context.runtime?.executionStatus == "running" {
                return Self(id: .worker, tone: .progress, symbol: "person.crop.circle.fill",
                            summary: "Worker: running; identity not yet reported")
            }
            return Self(id: .worker, tone: .neutral, symbol: "person.crop.circle", summary: "Worker: none running")
        }
        guard live.activity != .terminated else {
            return Self(id: .worker, tone: .neutral, symbol: "person.crop.circle", summary: "Worker: none running")
        }
        let needsAttention = live.needsAttention
        let activity = AgentActivityState(runtime: nil, liveState: live).tooltip
        let progress = live.recoveryStatus ?? live.liveStatus ?? live.currentTool
        let detailLines = [live.model, activity, progress]
            .compactMap { $0 }
            .filter { !$0.isEmpty }
        var result = Self(id: .worker, tone: needsAttention ? (live.recoveryStatus == nil ? .attention : .pending) : .progress,
                    symbol: "person.crop.circle.fill",
                    summary: "Worker: \(live.displayName)",
                    detail: detailLines.joined(separator: "\n"), workerPersona: live.name)
        result.iconDescription = (["Worker: \(live.displayName)", activity, progress]
            .compactMap { $0 }.filter { !$0.isEmpty }).joined(separator: " — ")
        result.workerRunID = live.runId
        result.workerCheck = needsAttention ? context.workerCheck : nil
        return result
    }

    private static func toneFromEngine(_ raw: String) -> Tone {
        switch raw {
        case "good": return .good
        case "progress": return .progress
        case "pending": return .pending
        case "attention": return .attention
        default: return .neutral
        }
    }

    private static func blockerLinks(from blockers: [WaitBlockerRef]) -> [BuildLink] {
        blockers.compactMap { blocker in
            guard let raw = blocker.prURL, let url = URL(string: raw),
                  ["https", "http"].contains(url.scheme)
            else { return nil }
            let target = blocker.prLabel ?? blocker.title
            let suffix = blocker.stateLabel.map { " (\($0))" } ?? ""
            return BuildLink(name: "Open \(target)\(suffix)", url: url)
        }
    }

    private static func revision(_ task: WorkTask, context: WorkCardSnapshotContext, pr: URL?) -> Self {
        let active = pr != nil && task.hasInProgressRevision
        if active, let engineStatus = task.inProgressRevisionStatus {
            if engineStatus.reasonUnknown {
                RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: true)
            }
            let summary = "Revision: \(engineStatus.summary)"
            let detailLines = (engineStatus.detail ?? "")
                .split(separator: "\n")
                .map(String.init)
                .filter { !$0.isEmpty && $0 != summary && $0 != engineStatus.summary }
            var result = Self(
                id: .revision,
                tone: toneFromEngine(engineStatus.tone),
                symbol: "arrow.triangle.2.circlepath",
                summary: summary,
                detail: detailLines.joined(separator: "\n"),
                link: pr
            )
            result.blockerLinks = blockerLinks(from: engineStatus.blockers)
            return result
        }
        let blocked = active && task.inRevisionBlockedOnly
        let reasons = context.inReviewRevisions.compactMap(\.blockedReason)
        let actionable = ["human", "review_feedback", "merge_conflict", "ci_failure_exhausted", "deletion_signoff"]
        let needsHuman = reasons.contains { actionable.contains($0) }
        let summary: String
        if !blocked {
            summary = active ? "Revision: queued or running" : "Revision: none in flight"
        } else if needsHuman {
            summary = "Revision: needs attention"
        } else if reasons.contains("dependency") {
            summary = "Revision: waiting for dependencies"
        } else {
            RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: false)
            summary = "Revision: blocked — reason unknown"
        }
        return Self(
            id: .revision,
            tone: blocked ? (needsHuman ? .attention : .pending) : active ? .progress : .neutral,
            symbol: "arrow.triangle.2.circlepath",
            summary: summary,
            detail: reasons.joined(separator: "\n"),
            link: pr
        )
    }
}
