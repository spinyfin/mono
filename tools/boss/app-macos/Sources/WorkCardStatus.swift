import Foundation
import os

/// Logs PR cards whose Revision status popover encounters a blocked revision
/// with no engine-reported block reason.
enum RevisionPopoverDiagnostics {
    private static let log = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "revision-popover")
    private static let reporter = OncePerCardReporter<UnknownRevisionBlockRecord>()

    struct UnknownRevisionBlockRecord: Equatable, Sendable {
        let taskID: String
        let prURL: String?
        let status: String
        let inRevisionBlockedOnly: Bool
        let hasEngineSummary: Bool
    }

    static func setObserverForTesting(_ handler: (@Sendable (UnknownRevisionBlockRecord) -> Void)?) {
        reporter.setObserverForTesting(handler)
    }

    static func resetForTesting() {
        reporter.resetForTesting()
    }

    static func reportUnknownRevisionBlock(task: WorkTask, pr: URL?, hasEngineSummary: Bool) {
        let record = UnknownRevisionBlockRecord(
            taskID: task.id,
            prURL: pr?.absoluteString,
            status: task.status,
            inRevisionBlockedOnly: task.inRevisionBlockedOnly,
            hasEngineSummary: hasEngineSummary
        )
        reporter.report(taskID: task.id, prURL: pr?.absoluteString ?? "", record: record) {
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
}

/// Logs PR cards whose AI review popover is in `reviewed_with_findings` without
/// a numeric finding count on `aiReviewBadge`.
enum AIReviewPopoverDiagnostics {
    private static let log = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "ai-review-popover")
    private static let reporter = OncePerCardReporter<MissingFindingCountRecord>()

    struct MissingFindingCountRecord: Equatable, Sendable {
        let taskID: String
        let prURL: String?
        let status: String
        let hasBadge: Bool
    }

    static func setObserverForTesting(_ handler: (@Sendable (MissingFindingCountRecord) -> Void)?) {
        reporter.setObserverForTesting(handler)
    }

    static func resetForTesting() {
        reporter.resetForTesting()
    }

    static func reportMissingFindingCount(task: WorkTask, pr: URL?) {
        let record = MissingFindingCountRecord(
            taskID: task.id,
            prURL: pr?.absoluteString,
            status: task.status,
            hasBadge: task.aiReviewBadge != nil
        )
        reporter.report(taskID: task.id, prURL: pr?.absoluteString ?? "", record: record) {
            log.notice(
                """
                AI review popover missing finding count: \
                id=\(task.id, privacy: .public) \
                pr=\(pr?.absoluteString ?? "nil", privacy: .public) \
                status=\(task.status, privacy: .public) \
                has_badge=\(task.aiReviewBadge != nil, privacy: .public)
                """
            )
        }
    }
}

/// The five positions never move. Unknown/missing evidence is neutral, not success.
struct WorkCardStatus: Equatable, Identifiable {
    enum Kind: String, CaseIterable { case ci, aiReview, merge, worker, revision }
    enum Tone { case good, progress, pending, attention, neutral }

    let id: Kind
    var tone: Tone
    var symbol: String
    var summary: String
    /// True when this status renders in the red needs-human-attention state on kanban cards.
    var needsHumanAttention: Bool { tone == .attention }
    var iconDescription: String? = nil
    var iconLabel: String { iconDescription ?? summary }
    /// Merge-queue position, or the attached-worker count when more than one.
    var iconBadgeText: String? {
        if let position { return String(position) }
        if let workerCount, workerCount > 1 {
            return workerCount > 9 ? "9+" : String(workerCount)
        }
        return nil
    }
    var workerRunID: String? = nil
    var workerCheck: LiveWorkerStateStore.CheckState? = nil
    var attachedWorkers: [WorkCardAttachedWorker] = []
    /// Count badge on the worker icon when more than one worker is attached.
    var workerCount: Int? = nil
    var workItemID: String? = nil
    var prCheck: LiveWorkerStateStore.CheckState? = nil
    var position: Int? = nil
    var detail: String = ""
    var retryReason: String?
    var retryAt: Int64?
    var retrySupplement: String?

    func detailCaption(now: Date = Date()) -> String {
        guard let retryReason, let retryAt else { return detail }
        return [FriendlyDate.scheduledAction(reason: retryReason, epochSeconds: retryAt, action: "retries", now: now),
                retrySupplement].compactMap { $0 }.joined(separator: "\n")
    }
    var timestampTooltip: String? = nil

    /// Composed hover text for `detail`: keeps the full detail, with engine
    /// instants localized, then appends their exact local times and any labeled
    /// absolute timestamp on their own lines rather than replacing it.
    var detailHelpText: String {
        let prose = FriendlyDateProse.engine(detailCaption())
        let retry = FriendlyDate.absolute(epochSeconds: retryAt).map { "Retries: \($0)" }
        return [prose.text, prose.help, retry, timestampTooltip]
            .compactMap { $0 }
            .filter { !$0.isEmpty }
            .joined(separator: "\n")
    }
    var repairReview: WorkMergeRepairReview? = nil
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
    var builds: [BuildLink] = []
    /// Concrete blocking PR links (e.g. a dependency PR a revision waits on).
    var blockerLinks: [BuildLink] = []
    var requestMerge: Bool = false
    var checks: [CheckItem] = []
    var footerNote: String? = nil
    var linkTitle: String = "Open pull request"
    var secondaryLink: URL? = nil
    var secondaryLinkTitle: String? = nil
    var workerPersona: String? = nil
    var prerequisites: [WorkBlockedPrerequisite] = []
    /// When set, the CI popover offers Try again for this work item.
    var grantCiFixWorkItemID: String? = nil
    /// Why Try again is disabled (live revision, closed, or merged).
    var grantCiFixDisabledReason: String? = nil
    /// Live CI-fix revision status shown after a grant (or while one is queued).
    var ciFixRevisionStatus: String? = nil
    /// True while the extra CI-fix grant request is in flight.
    var grantCiFixPending: Bool = false
    /// Engine or send failure for the last Try again press; shown inline.
    var grantCiFixError: String? = nil
    struct StartAIReviewTarget: Equatable {
        let workItemID: String
        let prNumber: Int
        let repo: String
    }
    /// Non-nil when the AI review popover offers a "Start review" action.
    var startAIReviewTarget: StartAIReviewTarget? = nil
    /// True while the start-review request is in flight.
    var startAIReviewPending: Bool = false
    /// Plain-language error for the last start-review attempt; shown inline.
    var startAIReviewError: String? = nil
    /// Merge only: the engine's sentence naming who moves the merge forward.
    var nextStep: String? = nil
    /// Merge only: true when that actor is the person looking at the card.
    var waitsOnPerson: Bool = false
    /// Merge only: the step the popover offers the person.
    var mergeAction: WorkMergePopoverAction? = nil
    /// Merge only: true when pressing `requestMerge` retries a failed or paused conflict fix.
    var retryConflictFix: Bool = false
    /// Merge only: work-item id of the running conflict-fix revision while Boss is resolving conflicts.
    var runningRevisionID: String? = nil

    /// True when the engine sent nothing for this status. The position is
    /// kept, so the other icons do not move, but nothing is drawn in it.
    var isAbsent: Bool = false

    static func build(task: WorkTask, context: WorkCardSnapshotContext) -> [Self] {
        let prIdentity = [task.prURL, task.revisionParentPrUrl].compactMap { raw -> (org: String, repo: String, number: String)? in
            guard let raw, let identity = parseGitHubPRURL(raw) else { return nil }
            return identity
        }.first
        let pr = prIdentity.flatMap {
            URL(string: "https://github.com/\($0.org)/\($0.repo)/pull/\($0.number)")
        }
        let checks = ci(task, context: context, pr: pr)
        let aiReview = resolveReview(task, context: context, pr: pr, prIdentity: prIdentity)
        var merging = merge(task, pr: pr)
        if merging.mergeAction == .startReview {
            merging.startAIReviewPending = context.aiReviewStartInFlight
            merging.startAIReviewError = context.aiReviewStartError
        }
        if !merging.isAbsent {
            let queueBuilds = parseCheckDetail(task.ciRequiredDetail).queueBuilds
            if !queueBuilds.isEmpty {
                merging.builds = queueBuilds
            } else if task.mergeQueueState != nil {
                merging.builds = checks.builds
            }
        }
        return [checks, aiReview, merging, worker(task, context), revision(task, context: context, pr: pr)]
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
        let infraRetrying = task.ciFailureClassifications.first?.isAutoRetry == true
        let repairEnded = ["failed", "abandoned"].contains(context.ciRepairStatus ?? "")
        // Exhausted budgets always win; only a non-blocked CI-fix revision whose
        // structured target matches the current failure counts as repairing.
        let repairing = !exhausted && (ciFixRevisionRunning || infraRetrying || (!repairEnded && (context.ciFailureBadge?.state == .inFlight || task.blockedReason == "ci_failure"
            || ["ci_transient_retrying", "ci_fix_revision_live"].contains(task.reviewBlockedCategory ?? ""))))
        let stopped = !repairing && !exhausted && repairEnded
        return CiRepairPresentation(exhausted: exhausted, repairing: repairing, stopped: stopped)
    }

    private struct ParsedCheckDetail {
        var headChecks: [CheckItem] = []
        var headBuilds: [BuildLink] = []
        var headLines: [String] = []
        var queueBuilds: [BuildLink] = []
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
                if let badge = context.ciFailureBadge {
                    let count = badge.attemptCountLabel
                    if !count.isEmpty {
                        result.summary += " · \(count)"
                    }
                }
                if repair.exhausted {
                    result.grantCiFixWorkItemID = task.id
                    if task.status == "done" {
                        result.grantCiFixDisabledReason = "This pull request has merged"
                    } else if task.status == "cancelled" {
                        result.grantCiFixDisabledReason = "This pull request is closed"
                    } else if task.hasInProgressCiFixRevision {
                        result.grantCiFixDisabledReason = "A CI-fix revision is already queued or running"
                    }
                }
                if task.blockedReason == "waiting_main_ci", let summary = task.blockedStatusSummary {
                    result.tone = .pending
                    result.summary = "CI: \(summary.summary)"
                    if let url = summary.parsedLinkURL {
                        result.blockerLinks.append(
                            BuildLink(name: summary.linkLabel ?? "Failing main build", url: url)
                        )
                    }
                } else if task.hasInProgressCiFixRevision {
                    result.ciFixRevisionStatus = task.inProgressRevisionStatus?.summary
                        ?? "CI-fix revision is queued"
                    if let rev = task.inProgressRevisionStatus, let url = rev.parsedLinkURL {
                        result.blockerLinks.append(
                            BuildLink(name: rev.linkLabel ?? "Failing main build", url: url)
                        )
                    }
                }
            case "in_progress":
                result = Self(id: .ci, tone: .progress, symbol: "clock", summary: "CI: checks running")
            default:
                break
            }
            result.workItemID = task.id
            result.prCheck = context.prCheck
            result.link = pr?.appendingPathComponent("checks")
            result.linkTitle = "Open checks and builds"
        }
        result.checks = parsed.headChecks
        result.builds = parsed.headBuilds
        var detailLines: [String] = []
        let visibleClassifications = task.ciRequiredState == "success"
            ? task.ciFailureClassifications.filter {
                $0.isAutoRetry || $0.sameHostRetry || $0.matchedSignature == "bg_coordinator"
            }
            : task.ciFailureClassifications
        for classification in visibleClassifications {
            let line = classification.summaryLine
            if !line.isEmpty && !detailLines.contains(line) {
                detailLines.append(line)
            }
        }
        detailLines.append(contentsOf: parsed.headLines)
        if context.showsCIAutoFixedBadge && context.ciFailureBadge == nil && effectiveState != "fail" {
            result.footerNote = "CI was automatically fixed."
            detailLines.append("CI was automatically fixed.")
        }
        result.detail = detailLines.uniquedLines().joined(separator: "\n")
        if let badge = context.ciFailureBadge {
            result.grantCiFixPending = badge.grantIsPending
            result.grantCiFixError = badge.grantError
        }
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
        "driver_cli_admission",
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

    private static func resolveReview(
        _ task: WorkTask,
        context: WorkCardSnapshotContext,
        pr: URL?,
        prIdentity: (org: String, repo: String, number: String)?
    ) -> Self {
        var result = Self(id: .aiReview, tone: .neutral, symbol: "checkmark.shield", summary: "AI review: not started")
        var waitDetailLines: [String] = []
        let lastReviewedShort = task.lastReviewedSha.flatMap { raw -> String? in
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : String(trimmed.prefix(7))
        }
        let finishedRevisions = finishedRevisionSummary(task: task, context: context)
        let waitOverride = reviewWaitStatus(runtime: context.runtime, lastReviewedShort: lastReviewedShort)
        let reviewActive = task.aiReviewing
            || ["reviewing", "review_queued"].contains(task.aiReviewState ?? "")
            || task.reviewBlockedCategory == "review_readmission_pending"
            || ["review_batch", "review_reservation"].contains(context.runtime?.dispatchWaitReason ?? "")
        let reviewCompleted = ["reviewed_all_clear", "reviewed_clean_pending", "reviewed_with_findings"]
            .contains(task.aiReviewState ?? "")
        if pr != nil && context.aiReviewStartQueued && !reviewActive && !reviewCompleted {
            result = Self(id: .aiReview, tone: .progress, symbol: "clock", summary: "AI review: queued")
            result.detail = "Review queued for the current head."
            result.link = pr
            return result
        }
        if pr != nil {
            switch task.aiReviewState {
            case "reviewed_all_clear", "reviewed_clean_pending":
                // Clean describes review alone, independent of CI, mergeability and revisions.
                let summary = finishedRevisions.map { "AI review: current head is clean (addressed by \($0))" }
                    ?? "AI review: current head is clean"
                result = Self(id: .aiReview, tone: .good, symbol: "checkmark.shield.fill", summary: summary)
                if let count = task.aiReviewBadge?.findingCount, count > 0 {
                    result.summary = "AI review: \(count) non-blocking finding\(count == 1 ? "" : "s")"
                    result.symbol = "text.bubble"
                } else if task.aiReviewBadge?.skipGateOutcome == "skipped_noop_clean" {
                    result.summary = "AI review: clean (unchanged from reviewed head)"
                }
            case "reviewed_with_findings":
                let summary: String
                let base = task.aiReviewBadge.flatMap { $0.label.isEmpty ? nil : $0.label } ?? "AI review: findings"
                if let finishedRevisions {
                    summary = "\(base), addressed by \(finishedRevisions)"
                } else if let revTitle = task.aiReviewBadge?.findingsRevisionTitle {
                    let statusText = task.aiReviewBadge?.findingsRevisionStatus.map { " (\($0))" } ?? ""
                    summary = "\(base), addressed by \(revTitle)\(statusText)"
                } else {
                    summary = base
                }
                result = Self(id: .aiReview, tone: .pending, symbol: "exclamationmark.shield.fill", summary: summary)
            case "reviewing":
                result = Self(id: .aiReview, tone: .progress, symbol: "brain", summary: "AI review: running")
            case "review_queued":
                if let wait = waitOverride {
                    result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                    waitDetailLines = wait.extraDetail
                } else {
                    result = Self(id: .aiReview, tone: .progress, symbol: "clock", summary: "AI review: queued")
                }
            case "stale":
                if let wait = waitOverride {
                    result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                    waitDetailLines = wait.extraDetail
                } else {
                    result.summary = lastReviewedShort
                        .map { "AI review: stale (older head \($0), current head not reviewed)" }
                        ?? "AI review: stale (older head, current head not reviewed)"
                }
            case "review_not_required":
                if let outcome = task.aiReviewBadge?.skipGateOutcome,
                   ["skipped_cycle_cap", "skipped_noop"].contains(outcome),
                   let label = task.aiReviewBadge?.label {
                    result.summary = label
                } else if !task.hasInProgressRevision, task.aiReviewBadge?.label == "Findings addressed" {
                    result.summary = finishedRevisions.map { "AI review: findings addressed by \($0)" }
                        ?? "AI review: findings addressed"
                } else if let sha = lastReviewedShort {
                    result.summary = "AI review: none scheduled on current head (last reviewed \(sha))"
                } else {
                    result.summary = "AI review: none scheduled"
                }
            case "not_reviewed":
                switch task.reviewBlockedCategory {
                case "review_gave_up", "review_unreviewed_after_reap":
                    result = Self(id: .aiReview, tone: .attention, symbol: "exclamationmark.shield.fill",
                                  summary: "AI review: failed without a verdict; needs attention")
                case "review_readmission_pending":
                    result = Self(id: .aiReview, tone: .progress, symbol: "clock",
                                  summary: "AI review: replacement pending")
                default:
                    if let outcome = task.aiReviewBadge?.skipGateOutcome,
                       ["skipped_cycle_cap", "skipped_noop"].contains(outcome),
                       context.runtime?.dispatchWaitReason == "human_review",
                       let label = task.aiReviewBadge?.label {
                        result.summary = label
                    } else if let wait = waitOverride {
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
                    result = Self(id: .aiReview, tone: .attention, symbol: "exclamationmark.shield.fill",
                                  summary: "AI review: failed without a verdict; needs attention")
                case "review_readmission_pending":
                    result = Self(id: .aiReview, tone: .progress, symbol: "clock",
                                  summary: "AI review: replacement pending")
                default:
                    if task.aiReviewing {
                        result = Self(id: .aiReview, tone: .progress, symbol: "brain", summary: "AI review: running")
                    } else if let wait = waitOverride {
                        result = Self(id: .aiReview, tone: wait.tone, symbol: wait.symbol, summary: wait.summary)
                        waitDetailLines = wait.extraDetail
                    } else if let sha = lastReviewedShort, task.aiReviewState == nil {
                        result.summary = "AI review: stale (older head \(sha), current head not reviewed)"
                    }
                }
            }
        }
        // Tone and freshness come strictly from `aiReviewState` and `lastReviewedSha`;
        // structured finding counts and severity breakdowns come from `aiReviewBadge`.
        let tooltipText = trimmedAIReviewTooltip(
            task.aiReviewBadge?.composedTooltip,
            outcome: task.aiReviewBadge?.skipGateOutcome
        )
        var detailLines = (waitDetailLines + [task.reviewBlockedReason, tooltipText].compactMap { $0 })
            .filter { !$0.isEmpty && $0 != result.summary }
        if task.aiReviewState == "reviewed_with_findings" {
            let revisionSuffix = findingsRevisionSuffix(task)
            if let count = task.aiReviewBadge?.findingCount, count > 0 {
                let countLabel = "\(count) \(count == 1 ? "finding" : "findings")"
                let breakdownSuffix = task.aiReviewBadge?.severityCounts?.formattedBreakdown.map { " (\($0))" } ?? ""
                detailLines.append("\(countLabel)\(breakdownSuffix)\(revisionSuffix)")
            } else {
                AIReviewPopoverDiagnostics.reportMissingFindingCount(task: task, pr: pr)
                detailLines.append("Findings: see review\(revisionSuffix)")
            }
        }
        result.detail = detailLines.uniquedLines().joined(separator: "\n")
        result.link = pr
        let isExplicitStartRequired = pr != nil
            && task.status != "done"
            && task.status != "cancelled"
            && !reviewActive
            && (["skipped_cycle_cap", "skipped_noop"].contains(task.aiReviewBadge?.skipGateOutcome ?? "")
                || task.aiReviewState == "review_not_required")
            && (task.aiReviewState == "review_not_required"
                || (task.aiReviewState == "not_reviewed" && waitOverride == nil))
        if isExplicitStartRequired, let prIdentity, let prNumber = Int(prIdentity.number) {
            result.startAIReviewTarget = StartAIReviewTarget(
                workItemID: task.id,
                prNumber: prNumber,
                repo: "\(prIdentity.org)/\(prIdentity.repo)"
            )
            if ["skipped_cycle_cap", "skipped_noop"].contains(task.aiReviewBadge?.skipGateOutcome ?? "") {
                result.tone = .pending
                result.symbol = "exclamationmark.shield.fill"
            }
            result.startAIReviewPending = context.aiReviewStartInFlight
            result.startAIReviewError = context.aiReviewStartError
        }
        return result
    }

    private static func trimmedAIReviewTooltip(_ tooltip: String?, outcome: String?) -> String? {
        guard let tooltip, !tooltip.isEmpty else { return nil }
        guard outcome == "skipped_cycle_cap" else { return tooltip }
        let verboseCycleLimit = "Automatic review stopped at the cycle limit. This head is not cleared by AI review. Start a review explicitly to review this head; no automatic review is queued."
        let trimmedCycleLimit = "Automatic review stopped at the cycle limit. The current head has not been reviewed. Start a review to review it."
        if tooltip.contains(verboseCycleLimit) {
            return tooltip.replacingOccurrences(of: verboseCycleLimit, with: trimmedCycleLimit)
        }
        return tooltip
    }

    /// Open-revision suffix for the findings popover. Prefers the engine's
    /// revision status; otherwise distinguishes blocked from queued work.
    private static func findingsRevisionSuffix(_ task: WorkTask) -> String {
        if let engineStatus = task.inProgressRevisionStatus {
            return "; revision \(engineStatus.summary)"
        }
        if task.inRevisionBlockedOnly {
            return "; revision blocked"
        }
        if task.hasInProgressRevision {
            return "; revision queued or running"
        }
        return ""
    }

    /// Renders the engine's merge status and nothing else: who acts next, the
    /// tone and the copy are the engine's to decide, so raw mergeability and
    /// blocking state are not read here.
    private static func merge(_ task: WorkTask, pr: URL?) -> Self {
        let symbol = "arrow.triangle.branch"
        guard let status = task.mergePopoverStatus else {
            return Self(id: .merge, tone: .neutral, symbol: symbol, summary: "", isAbsent: true)
        }
        let tone: Tone = switch status.tone {
        case "good": .good
        case "attention": .attention
        case "pending": .pending
        case "progress": .progress
        default: .neutral
        }
        let retryIntent = task.mergeIntent.flatMap {
            $0.isActive && $0.retryAt != nil && status.detail == $0.detail ? $0 : nil
        }
        let retryDetail = retryIntent?.friendlyDetail
        let detail = [retryDetail ?? status.detail, task.fileCountAllowance?.summary]
            .compactMap { $0 }
            .filter { !$0.isEmpty }
            .joined(separator: "\n")
        let sanitizedDetail = sanitizeUnshownChangesCopy(
            detail,
            hasShownChanges: status.repairReview?.items.isEmpty == false
        )
        var result = Self(id: .merge, tone: tone, symbol: symbol,
                          summary: status.summary, detail: sanitizedDetail,
                          repairReview: status.repairReview, link: pr)
        result.retryAt = retryIntent?.retryAt
        result.retryReason = retryIntent?.detail?.replacingOccurrences(of: "; Boss will retry automatically", with: "")
        result.retrySupplement = task.fileCountAllowance?.summary
        result.requestMerge = status.requestMerge
        result.nextStep = status.nextStep
        result.waitsOnPerson = status.nextActor == "human"
        result.mergeAction = status.action.flatMap(WorkMergePopoverAction.init(rawValue:))
            ?? (status.requestMerge ? .requestMerge : nil)
        result.retryConflictFix = status.retryConflictFix
        result.runningRevisionID = status.runningRevisionID
        let queue = MergeQueueDetail.parse(task.mergeQueueDetail)
        result.timestampTooltip = queue?.enqueuedAt.flatMap { FriendlyDate.absolute($0) }.map { "Queued: \($0)" }
        if (task.mergeQueueState == "queued" || task.mergeQueueState == "auto_merge_enabled"
            || task.mergeIntent?.isActive == true), task.mergeQueueState != "merged",
           queue?.isTrunkTerminal != true, queue?.state != "merged" {
            result.position = queue?.position
            result.secondaryLink = queue?.parsedQueueURL
            result.secondaryLinkTitle = result.secondaryLink == nil ? nil : "Open merge queue"
        }
        return result
    }

    /// Never refer to "the changes above" when no difference list is shown above.
    private static func sanitizeUnshownChangesCopy(_ text: String, hasShownChanges: Bool) -> String {
        guard !hasShownChanges, text.localizedCaseInsensitiveContains("review the changes above") else {
            return text
        }
        return text
            .replacingOccurrences(
                of: "Your action: review the changes above, then merge again.",
                with: "Your action: open the pull request’s changed files to compare the latest commits with the approved changes, then request the merge again."
            )
            .replacingOccurrences(
                of: "Review the changes above, then merge again.",
                with: "Open the pull request’s changed files to compare the latest commits with the approved changes, then request the merge again."
            )
    }

    private static func worker(_ task: WorkTask, _ context: WorkCardSnapshotContext) -> Self {
        let attached = context.attachedWorkers.isEmpty
            ? context.liveState.map { [$0] } ?? []
            : context.attachedWorkers
        let running = attached.filter { $0.activity != .terminated }
        if running.isEmpty {
            if context.runtime?.executionStatus == "running" {
                var unknown = Self(id: .worker, tone: .progress, symbol: "person.crop.circle.fill",
                                   summary: "Worker: running; identity not yet reported")
                unknown.workerRunID = context.runtime?.executionID
                return unknown
            }
            return Self(id: .worker, tone: .neutral, symbol: "person.crop.circle", summary: "Worker: none running")
        }
        let resolving = context.column == .doing
            && task.status == "blocked"
            && task.blockedReason == "merge_conflict"
        let presented = running.map {
            WorkCardAttachedWorkers.present($0, resolvingConflict: resolving)
        }
        if running.count == 1, let live = running.first {
            return singleWorker(live, presented: presented, context: context)
        }
        return multipleWorkers(running, presented: presented, context: context)
    }

    private static func singleWorker(
        _ live: WorkerLiveState,
        presented: [WorkCardAttachedWorker],
        context: WorkCardSnapshotContext
    ) -> Self {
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
        result.attachedWorkers = presented
        return result
    }

    private static func multipleWorkers(
        _ running: [WorkerLiveState],
        presented: [WorkCardAttachedWorker],
        context: WorkCardSnapshotContext
    ) -> Self {
        let attention = running.first(where: \.needsAttention)
        let needsAttention = attention != nil
        let names = presented.map(\.displayName)
        let summary = "Workers: \(names.joined(separator: ", "))"
        var result = Self(
            id: .worker,
            tone: needsAttention ? (attention?.recoveryStatus == nil ? .attention : .pending) : .progress,
            symbol: "person.crop.circle.fill",
            summary: summary
        )
        result.iconDescription = summary
        result.workerRunID = attention?.runId ?? running.first?.runId
        result.workerCheck = needsAttention ? context.workerCheck : nil
        result.attachedWorkers = presented
        result.workerCount = running.count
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

    private static func blockerLinks(
        from blockers: [WaitBlockerRef],
        excludingWorkItemIDs coveredIDs: Set<String> = []
    ) -> [BuildLink] {
        blockers.compactMap { blocker in
            if coveredIDs.contains(blocker.workItemID) { return nil }
            guard let raw = blocker.prURL, let url = URL(string: raw),
                  ["https", "http"].contains(url.scheme)
            else { return nil }
            let target = blocker.prLabel ?? blocker.title
            let suffix = blocker.stateLabel.map { " (\($0))" } ?? ""
            return BuildLink(name: "Open \(target)\(suffix)", url: url)
        }
    }

    private static func filteredDetailLines(
        _ rawDetail: String?,
        excludingSummaries excluded: [String],
        blockers: [WaitBlockerRef],
        prerequisites: [WorkBlockedPrerequisite]
    ) -> String {
        let coveredIDs = Set(prerequisites.map(\.workItemID))
        let coveredBlockerLines: Set<String> = Set(
            blockers
                .filter { coveredIDs.contains($0.workItemID) }
                .map { blocker in
                    let state = blocker.stateLabel ?? blocker.status
                    if let pr = blocker.prLabel, !pr.isEmpty {
                        return "\(blocker.title) — \(pr) (\(state))"
                    }
                    if let shortID = blocker.shortID {
                        let prefix = blocker.kind == "project" ? "P" : "T"
                        return "\(prefix)\(shortID): \(blocker.title) (\(state))"
                    }
                    return "\(blocker.title) (\(state))"
                }
        )
        let lines = (rawDetail ?? "")
            .split(separator: "\n")
            .map(String.init)
            .filter { line in
                !line.isEmpty && !excluded.contains(line) && !coveredBlockerLines.contains(line)
            }
        return lines.joined(separator: "\n")
    }

    private static func revision(_ task: WorkTask, context: WorkCardSnapshotContext, pr: URL?) -> Self {
        let active = pr != nil && task.hasInProgressRevision
        let blockedRevision = active && task.inRevisionBlockedOnly
        if active, let engineStatus = task.inProgressRevisionStatus {
            if engineStatus.reasonUnknown {
                RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: true)
            }
            let revBlock = task.revisionBlockState
            let prerequisites = revBlock?.prerequisites ?? task.blockedPrerequisites
            let coveredIDs = Set(prerequisites.map(\.workItemID))
            let needsHumanAction = (revBlock?.needsHumanAction == true)
                || prerequisites.contains(where: \.needsHumanAction)
            let tone: Tone = needsHumanAction ? .attention : toneFromEngine(engineStatus.tone)
            let summary = "Revision: \(engineStatus.summary)"
            let detail = filteredDetailLines(
                engineStatus.detail,
                excludingSummaries: [summary, engineStatus.summary],
                blockers: engineStatus.blockers,
                prerequisites: prerequisites
            )
            var result = Self(
                id: .revision,
                tone: tone,
                symbol: "arrow.triangle.2.circlepath",
                summary: summary,
                detail: detail,
                link: pr,
                prerequisites: prerequisites
            )
            result.blockerLinks = blockerLinks(from: engineStatus.blockers, excludingWorkItemIDs: coveredIDs)
            if let url = engineStatus.parsedLinkURL {
                result.blockerLinks.append(
                    BuildLink(name: engineStatus.linkLabel ?? "Failing main build", url: url)
                )
            }
            return result
        }
        if blockedRevision {
            if let revBlock = task.revisionBlockState {
                if revBlock.summary.localizedCaseInsensitiveContains("reason unknown") {
                    RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: true)
                }
                return Self(id: .revision, tone: revBlock.needsHumanAction ? .attention : .pending,
                            symbol: "arrow.triangle.2.circlepath",
                            summary: revBlock.summary,
                            detail: revBlock.details.joined(separator: "\n"),
                            link: pr,
                            prerequisites: revBlock.prerequisites)
            }
            RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: false)
            let reasons = context.inReviewRevisions.compactMap(\.blockedReason)
            return Self(id: .revision, tone: .pending,
                        symbol: "arrow.triangle.2.circlepath",
                        summary: "Revision: blocked — reason unknown",
                        detail: reasons.joined(separator: "\n"), link: pr,
                        prerequisites: task.blockedPrerequisites)
        }
        if task.status == "blocked" {
            let symbol = task.kind == "revision" ? "arrow.triangle.2.circlepath" : "exclamationmark.octagon.fill"
            if let engineStatus = task.blockedStatusSummary {
                if engineStatus.reasonUnknown {
                    RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: true)
                }
                let blockState = task.blockState
                let prerequisites = blockState?.prerequisites ?? task.blockedPrerequisites
                let coveredIDs = Set(prerequisites.map(\.workItemID))
                let needsHumanAction = (blockState?.needsHumanAction == true)
                    || prerequisites.contains(where: \.needsHumanAction)
                let tone: Tone = needsHumanAction ? .attention : toneFromEngine(engineStatus.tone)
                let summary = engineStatus.summary
                let detail = filteredDetailLines(
                    engineStatus.detail,
                    excludingSummaries: [summary],
                    blockers: engineStatus.blockers,
                    prerequisites: prerequisites
                )
                var result = Self(
                    id: .revision,
                    tone: tone,
                    symbol: symbol,
                    summary: summary,
                    detail: detail,
                    link: pr,
                    prerequisites: prerequisites
                )
                result.blockerLinks = blockerLinks(from: engineStatus.blockers, excludingWorkItemIDs: coveredIDs)
                return result
            }
            if let blockState = task.blockState {
                if blockState.summary.localizedCaseInsensitiveContains("reason unknown") {
                    RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: true)
                }
                return Self(id: .revision, tone: blockState.needsHumanAction ? .attention : .pending,
                            symbol: symbol,
                            summary: blockState.summary,
                            detail: blockState.details.joined(separator: "\n"),
                            link: pr,
                            prerequisites: blockState.prerequisites)
            }
            RevisionPopoverDiagnostics.reportUnknownRevisionBlock(task: task, pr: pr, hasEngineSummary: false)
            let fallbackSummary = task.kind == "revision"
                ? "Revision: blocked — reason unknown"
                : "Blocked: reason unknown"
            let detail = (task.blockedDetail?.isEmpty == false ? task.blockedDetail : nil)
                ?? task.blockedReason
                ?? ""
            return Self(id: .revision, tone: .pending,
                        symbol: symbol,
                        summary: fallbackSummary,
                        detail: detail, link: pr,
                        prerequisites: task.blockedPrerequisites)
        }
        return Self(id: .revision, tone: active ? .progress : .neutral,
                    symbol: "arrow.triangle.2.circlepath",
                    summary: active ? "Revision: queued or running" : "Revision: none in flight",
                    detail: "", link: pr)
    }
}

extension Array where Element == String {
    /// Keeps first occurrence of each line. Used where independent sources
    /// can emit the same sentence onto one popover.
    func uniquedLines() -> [String] {
        var seen = Set<String>()
        return filter { seen.insert($0).inserted }
    }
}
