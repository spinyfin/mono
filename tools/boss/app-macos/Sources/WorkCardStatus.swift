import Foundation

/// The five positions never move. Unknown/missing evidence is neutral, not success.
struct WorkCardStatus: Equatable, Identifiable {
    enum Kind: String, CaseIterable { case ci, aiReview, merge, worker, revision }
    enum Tone { case good, progress, pending, attention, neutral }

    let id: Kind
    let tone: Tone
    let symbol: String
    let summary: String
    var position: Int? = nil
    var detail: String = ""
    var link: URL? = nil
    struct BuildLink: Equatable { let name: String; let url: URL }
    var builds: [BuildLink] = []
    var linkTitle: String = "Open pull request"

    static func build(task: WorkTask, context: WorkCardSnapshotContext) -> [Self] {
        let pr = [task.prURL, task.revisionParentPrUrl].compactMap { raw -> URL? in
            guard let raw, let identity = parseGitHubPRURL(raw) else { return nil }
            return URL(string: "https://github.com/\(identity.org)/\(identity.repo)/pull/\(identity.number)")
        }.first
        let checks = ci(task, context: context, pr: pr)
        var merging = merge(task, pr: pr)
        if task.mergeQueueState != nil {
            merging.detail += "\n" + checks.summary + "\n" + checks.detail
            merging.builds = checks.builds
        }
        return [checks, review(task, pr: pr), merging, worker(context), revision(task, pr: pr)]
    }

    private static func ci(_ task: WorkTask, context: WorkCardSnapshotContext, pr: URL?) -> Self {
        var result = Self(id: .ci, tone: .neutral, symbol: "checkmark.circle", summary: "CI: no run reported")
        if pr != nil {
            switch task.mergeBlockingState?.kind == MergeBlockingKind.queueRejectedCi ? "fail" : task.ciRequiredState {
            case "success": result = Self(id: .ci, tone: .good, symbol: "checkmark.circle.fill", summary: "CI: all required checks passed")
            case "fail":
                let exhausted = context.ciFailureBadge?.state == .exhausted || task.blockedReason == "ci_failure_exhausted"
                let stopped = ["failed", "abandoned"].contains(context.ciRepairStatus ?? "")
                let repairing = !exhausted && !stopped && (context.ciFailureBadge?.state == .inFlight || task.blockedReason == "ci_failure")
                result = Self(id: .ci, tone: exhausted || stopped ? .attention : repairing ? .pending : .neutral, symbol: "xmark.circle.fill",
                              summary: stopped ? "CI: failed, automatic repair stopped" : exhausted ? "CI: failed, automatic repair exhausted" : repairing ? "CI: failed, automatic repair in progress" : "CI: failed, repair eligibility not reported")
            case "in_progress": result = Self(id: .ci, tone: .progress, symbol: "clock", summary: "CI: checks running")
            default: break
            }
            result.link = pr?.appendingPathComponent("checks")
            result.linkTitle = "Open checks and builds"
        }
        if let data = task.ciRequiredDetail?.data(using: .utf8),
           let checks = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            result.builds = checks.compactMap { check in
                guard let raw = check["target_url"] as? String, let url = URL(string: raw),
                      ["https", "http"].contains(url.scheme) else { return nil }
                return BuildLink(name: check["name"] as? String ?? "Build", url: url)
            }
            result.detail = checks.compactMap { check in
                guard let name = check["name"] as? String else { return nil }
                return (check["conclusion"] as? String).map { "\(name): \($0)" } ?? name
            }.joined(separator: "\n")
        }
        if result.detail.isEmpty { result.detail = result.summary }
        return result
    }

    private static func review(_ task: WorkTask, pr: URL?) -> Self {
        var result = Self(id: .aiReview, tone: .neutral, symbol: "checkmark.shield", summary: "AI review: not started")
        if pr != nil {
            switch task.aiReviewState {
            case "reviewed_all_clear", "reviewed_clean_pending":
                // Clean describes review alone, independent of CI, mergeability and revisions.
                result = Self(id: .aiReview, tone: .good, symbol: "checkmark.shield.fill", summary: "AI review: current head is clean")
            case "reviewed_with_findings":
                result = Self(id: .aiReview, tone: .pending, symbol: "exclamationmark.shield.fill",
                              summary: "AI review: findings, automatic revision flow")
            case "reviewing":
                result = Self(id: .aiReview, tone: .progress, symbol: "brain", summary: "AI review: running")
            case "review_queued":
                result = Self(id: .aiReview, tone: .progress, symbol: "clock", summary: "AI review: queued")
            case "not_reviewed":
                result = Self(id: .aiReview, tone: .neutral, symbol: "checkmark.shield", summary: "AI review: current head not reviewed")
            case "review_not_required":
                result = Self(id: .aiReview, tone: .neutral, symbol: "checkmark.shield", summary: "AI review: none scheduled")
            default: break
            }
        }
        // The wire carries prose but no finding count or stale-head flag. Do not
        // scrape either from labels, markdown or the tooltip's historical SHA.
        result.detail = task.aiReviewBadge?.tooltip ?? result.summary
        if task.aiReviewState == "reviewed_with_findings" {
            result.detail += "\nFinding count is not supplied by the engine."
        }
        result.link = pr
        return result
    }

    private static func merge(_ task: WorkTask, pr: URL?) -> Self {
        let symbol = "arrow.triangle.branch"
        let queue = MergeQueueDetail.parse(task.mergeQueueDetail)
        let blocking = task.mergeBlockingState
        var result = Self(id: .merge, tone: .neutral, symbol: symbol, summary: "Merge: not requested", link: pr)
        guard pr != nil else { return result }
        if let error = queue?.disarmError {
            result = Self(id: .merge, tone: .attention, symbol: "nosign", summary: "Merge: could not pause merging", detail: error)
        } else if queue?.state == "merged" {
            result = Self(id: .merge, tone: .good, symbol: symbol, summary: "Merge: merged")
        } else if blocking?.kind == MergeBlockingKind.resolvingConflict || task.mergeQueueState == "resolving_conflicts" {
            result = Self(id: .merge, tone: .progress, symbol: symbol, summary: "Merge: resolving conflicts")
        } else if task.conflictResolutionDeferred && task.blockedReason != "merge_conflict"
                    && (PrMergeability.isConflicting(task.prMergeableState)
                        || blocking.map { MergeBlockingKind.conveysConflict($0.kind) } == true) {
            result = Self(id: .merge, tone: .pending, symbol: symbol, summary: "Merge: conflicts resolve when merge is requested")
        } else if PrMergeability.isConflicting(task.prMergeableState)
                    || blocking.map({ MergeBlockingKind.conveysConflict($0.kind) }) == true {
            result = Self(id: .merge, tone: .attention, symbol: "exclamationmark.triangle.fill", summary: "Merge: conflict needs attention")
        } else if blocking?.kind == MergeBlockingKind.queueRejected || blocking?.kind == MergeBlockingKind.mergeBlocked {
            result = Self(id: .merge, tone: task.mergeIntent?.isActive == true ? .progress : .attention,
                          symbol: "nosign", summary: "Merge: " + (blocking?.statusLine ?? "request rejected"))
        } else if task.mergeQueueState == "queued" {
            let position = queue?.position.map { ", position \($0)" } ?? ""
            let waiting = queue?.displayState.map { ", \($0)" } ?? ""
            result = Self(id: .merge, tone: .progress, symbol: symbol,
                          summary: "Merge: in queue" + position + waiting, position: queue?.position)
        } else if task.mergeQueueState == "auto_merge_enabled" || task.mergeIntent?.isActive == true {
            result = Self(id: .merge, tone: .progress, symbol: symbol, summary: "Merge: requested, waiting for readiness")
        }
        // CI-caused rejection belongs to CI alone; an ended intent stays neutral.
        result.detail = [queue?.disarmError, blocking?.tooltip, queue?.statusLabel, queue?.displayState,
                         task.mergeIntent?.popoverText].compactMap { $0 }.joined(separator: "\n")
        if let reviewState = task.reviewRequiredState {
            result.detail += "\n" + PrReviewIndicator(state: reviewState, detail: task.reviewRequiredDetail).tooltipText
        }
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
        let needsAttention = live.activity == .errored || live.activity == .waitingForInput
            || live.activity == .waitOverdue || live.hungSince != nil || live.tmuxHosted == false
        let activity = AgentActivityState(runtime: nil, liveState: live).tooltip
        let progress = live.recoveryStatus ?? live.liveStatus ?? live.currentTool
        let identity = "\(live.displayName) · \(live.model)"
        return Self(id: .worker, tone: needsAttention ? (live.recoveryStatus == nil ? .attention : .pending) : .progress,
                    symbol: "person.crop.circle.fill",
                    summary: "Worker: \(identity) — \(activity)" + (progress.map { " · \($0)" } ?? ""),
                    detail: "\(identity)\n\(activity)" + (progress.map { "\n\($0)" } ?? ""))
    }

    private static func revision(_ task: WorkTask, pr: URL?) -> Self {
        let active = pr != nil && task.hasInProgressRevision
        let blocked = active && task.inRevisionBlockedOnly
        return Self(id: .revision, tone: blocked ? .attention : active ? .progress : .neutral,
                    symbol: "arrow.triangle.2.circlepath",
                    summary: blocked ? "Revision: needs attention" : active ? "Revision: queued or running" : "Revision: none in flight",
                    link: pr)
    }
}
