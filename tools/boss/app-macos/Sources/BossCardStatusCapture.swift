import AppKit
import SwiftUI

/// Real card views with deterministic wire-state fixtures, isolated from live work.
@MainActor
enum BossCardStatusCapture {
    private static var window: NSWindow?

    static func snapshot(_ index: Int, liveStatus: String = "Running the app tests", workerHung: Bool = false, recoveryStatus: String? = nil) -> WorkCardSnapshot {
        let names = ["No PR yet", "CI running", "CI failed", "AI findings",
                     "Conflict deferred", "Conflict needs attention", "Worker active", "Revision in flight", "In merge queue", "Merge requested waiting", "Dequeued",
                     "New head: CI recovered", "Current queue failure", "Human revision fixing CI"]
        var task = WorkTask(
            id: "card-status-\(index)", productID: "fixture", projectID: "project", kind: "task",
            name: names[index], description: "", status: index == 0 ? "todo" : "in_review",
            priority: "medium", ordinal: index,
            prURL: index == 0 ? nil : "https://github.com/spinyfin/mono/pull/\(4160 + index)",
            deletedAt: nil, createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 40 + index
        if index > 0 {
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.aiReviewState = "reviewed_all_clear"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: clean", systemImage: "checkmark.shield", tooltip: "Current head reviewed clean"
            )
        }
        if index == 1 { task.ciRequiredState = "in_progress" }
        if index == 2 {
            task.blockedReason = "ci_failure_exhausted"
            task.ciRequiredState = "fail"
            task.ciRequiredDetail = #"[{"name":"mac-app-build","conclusion":"FAILURE"}]"#
            task.reviewSection = .blocked
            task.reviewBlockedReason = "CI failing on mac-app-build — CI-fix budget used; grant another attempt or fix"
        }
        if index == 3 {
            task.aiReviewState = "reviewed_with_findings"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: findings", systemImage: "exclamationmark.bubble",
                tooltip: "Review found issues in the current head", findingsMarkdown: "Check the error handling."
            )
        }
        if index == 4 || index == 5 {
            task.prMergeableState = "conflicting"
            task.conflictResolutionDeferred = index == 4
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                statusLine: index == 4 ? "Resolution waits for a merge request" : "Automatic conflict resolution failed",
                tooltip: index == 4 ? "Conflicts resolve when merge is requested" : "Conflict needs attention"
            )
        }
        if index == 8 {
            task.mergeQueueState = "queued"
            task.mergeQueueDetail = #"{"position":1,"state":"AWAITING_CHECKS"}"#
        }
        if index == 9 { task.mergeIntent = WorkMergeIntent(status: "active", detail: "Waiting for review") }
        if index == 10 {
            task.mergeBlockingState = WorkMergeBlockingState(kind: MergeBlockingKind.queueRejected,
                badgeLabel: "Rejected", statusLine: "Removed by queue policy", tooltip: "Queue policy rejected the request")
        }
        if index == 7 { task.hasInProgressRevision = true }
        let worker: WorkerLiveState? = index == 6 ? WorkerLiveState(
            name: "Spock", slotId: 1, runId: "capture-worker", model: "gpt-6",
            shellPid: 0, lastEventAt: nil, currentTool: "bazel", lastToolEndedAt: nil,
            activity: recoveryStatus == nil ? .working : .idle, liveStatus: liveStatus, liveStatusAt: nil,
            recoveryStatus: recoveryStatus, tmuxHosted: true, hungSince: workerHung ? "2026-12-03T12:00:00Z" : nil
        ) : nil
        if index == 6 { task.status = "active" }
        let column: WorkBoardColumnKey = index == 6 ? .doing : index == 0 ? .backlog : .review
        var context = WorkCardSnapshotContext(
            column: column,
            projectName: "Boss", liveState: worker,
            liveStatus: WorkCardLiveStatus.resolve(
                task: task, column: column, runtime: nil, liveState: worker
            ),
            showsTerminalButton: index > 0, showsMergeWhenReady: index > 0 && index != 6
        )
        if index == 2 {
            context.ciFailureBadge = CiFailureBadge(
                state: .exhausted, attemptsUsed: 4, budget: 3, attemptsGranted: 1
            )
        }
        if index == 10 {
            task.name = "Ready with every footer action"
            task.mergeBlockingState = nil
            task.hasAttachments = true
            task.reviewGuideLifecycle = "generating"
            task.reviewGuideReadableVersionId = "previous-guide"
            context.designDocPresentation = ProjectDesignDocAffordancePresentation(
                systemImage: "doc.text", tooltip: "Design doc",
                accessibilityLabel: "Open design doc", kind: .resolved
            )
            context.deferredScopeItems = [DeferredScopeAttention(
                item: WorkAttentionItem(
                    id: "attention", executionID: "fixture", workItemID: nil,
                    kind: "deferred_scope", status: "open", title: "Scope decision",
                    bodyMarkdown: "", createdAt: "", resolvedAt: nil, convertedTaskID: nil
                ), sourceWorkItemID: task.id
            )]
        }
        if index >= 11 {
            context.ciRepairStatus = "abandoned"
            if index >= 12 {
                task.ciRequiredState = "fail"
                task.ciRequiredDetail = #"[{"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/1"},{"name":"merge-group","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/2","surface":"merge_queue","pr_head_ci_state":"success"}]"#
                task.mergeBlockingState = WorkMergeBlockingState(kind: MergeBlockingKind.queueRejectedCi,
                    badgeLabel: "CI", statusLine: "Current head failed in queue", tooltip: "Required merge-group checks failed")
            }
            task.hasInProgressRevision = index == 13
            task.hasInProgressCiFixRevision = index == 13
        }
        return WorkCardSnapshot.build(task: task, context: context)
    }

    static func workerPopoverSnapshot(now: Date = WorkerStaleness.parse("2026-12-05T23:10:00Z") ?? Date()) -> WorkCardSnapshot {
        var task = WorkTask(
            id: "worker-popover", productID: "fixture", projectID: "project", kind: "chore",
            name: "Card worker popover lists review-batch members", description: "",
            status: "in_review", priority: "medium", ordinal: 1,
            prURL: "https://github.com/spinyfin/mono/pull/4257",
            deletedAt: nil, createdAt: "2026-12-05T12:00:00Z", updatedAt: "2026-12-05T12:00:00Z"
        )
        task.shortID = 4257
        task.ciRequiredState = "success"
        task.prMergeableState = "mergeable"
        task.aiReviewState = "reviewing"
        task.aiReviewing = true
        let reviewers = ["Chekov", "Seven"].enumerated().map { index, name in
            WorkerLiveState(
                name: name, slotId: 4 + index, runId: "review-\(index)", model: "grok-4",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
                activity: .working, liveStatus: "Reading the diff", liveStatusAt: nil,
                recoveryStatus: nil, tmuxHosted: true, agentType: "review",
                reviewStage: "reviewers", executionKind: "pr_review",
                startedAt: "2026-12-05T23:04:00Z", workItemId: task.id, prURL: task.prURL
            )
        }
        let runtime = WorkTaskRuntime(
            workItemID: task.id, executionStatus: "running", runStatus: "running",
            executionID: "row-exec", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil
        )
        return WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: .review, projectName: "Boss", runtime: runtime,
                attachedWorkers: reviewers, now: now, showsTerminalButton: true
            )
        )
    }

    static func workerPopoverStatus() -> WorkCardStatus {
        workerPopoverSnapshot().statuses.first { $0.id == .worker }!
    }

    static func ciPopoverStatus(_ variant: Int) -> WorkCardStatus {
        var task = WorkTask(
            id: "ci-popover-\(variant)", productID: "fixture", projectID: "project", kind: "task",
            name: "PR checks", description: "", status: "in_review", priority: "medium", ordinal: variant,
            prURL: "https://github.com/spinyfin/mono/pull/4181", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        var context = WorkCardSnapshotContext(column: .review)
        switch variant {
        case 0:
            task.ciRequiredState = "success"
            task.prMergeableState = "conflicting"
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                statusLine: "Pull request has merge conflicts",
                tooltip: "This pull request has merge conflicts with its base branch."
            )
            task.ciRequiredDetail = #"""
            [
                {"name":"buildkite/mono/bazel-build-test","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/101"},
                {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/102"},
                {"name":"buildkite/mono/mac-app-build","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/103"}
            ]
            """#
        case 1:
            task.ciRequiredState = "in_progress"
            context.prCheck = .checking
            task.ciRequiredDetail = #"""
            [
                {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/104"},
                {"name":"buildkite/mono/bazel-build-test","state":"pending","status_label":"running","target_url":"https://buildkite.com/spinyfin/mono/builds/105"},
                {"name":"buildkite/mono/mac-app-build","state":"pending","status_label":"queued","target_url":"https://buildkite.com/spinyfin/mono/builds/106"}
            ]
            """#
        default:
            task.ciRequiredState = "fail"
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.queueRejectedCi, badgeLabel: "Queue rejected: CI",
                statusLine: "Merge queue rejected due to failing checks",
                tooltip: "The merge queue evicted this pull request because required checks failed."
            )
            task.ciRequiredDetail = #"""
            [
                {"name":"buildkite/mono/bazel-build-test","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/107"},
                {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/108"},
                {"name":"buildkite/mono/bazel-build-test (merge queue)","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/109","surface":"merge_queue","pr_head_ci_state":"success"}
            ]
            """#
        }
        return WorkCardStatus.build(task: task, context: context).first { $0.id == .ci }!
    }

    static func workerCheckStatus(_ phase: Int) -> WorkCardStatus {
        var status = snapshot(6, liveStatus: "Exploring codebase with grep and read", workerHung: phase < 2)
            .statuses.first { $0.id == .worker }!
        if phase == 1 { status.workerCheck = .checking }
        return status
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let view = VStack(alignment: .leading, spacing: 20) {
            Text("Kanban card states").font(.title2.bold())
            ForEach(0..<4) { row in
                HStack(alignment: .top, spacing: 16) {
                    ForEach(0..<4) { column in
                        if row * 4 + column < 14 {
                        WorkBoardCardView(snapshot: snapshot(row * 4 + column), onFocusAgent: { _ in }, onOpenTerminal: {})
                            .frame(width: 280)
                        }
                    }
                }
            }
            HStack(alignment: .top, spacing: 20) {
                ForEach(0..<3) { phase in
                    WorkCardStatusDetail(status: workerCheckStatus(phase))
                        .padding(14)
                        .frame(width: 320, alignment: .leading)
                        .background(.background, in: RoundedRectangle(cornerRadius: 8))
                }
            }
            HStack(alignment: .top, spacing: 20) {
                ForEach(0..<3) { variant in
                    WorkCardStatusPopoverContent(status: ciPopoverStatus(variant))
                        .background(.background, in: RoundedRectangle(cornerRadius: 8))
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1216, height: 1360, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1216, height: 1360),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Card status capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func mergePopoverFixtures() -> [(String, WorkCardSnapshot)] {
        func baseTask(id: String, name: String, number: Int) -> WorkTask {
            var task = WorkTask(
                id: id, productID: "fixture", projectID: "project", kind: "task",
                name: name, description: "", status: "in_review",
                priority: "medium", ordinal: number,
                prURL: "https://github.com/spinyfin/mono/pull/\(number)",
                deletedAt: nil, createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
            )
            task.shortID = number
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.reviewRequiredState = "unknown"
            return task
        }

        // 0. GitHub merge-queue PR with position, local queued time, and Open merge queue link.
        var queued = baseTask(id: "mp-0", name: "Queued in GitHub merge queue", number: 4210)
        queued.aiReviewState = "reviewed_all_clear"
        queued.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal.fill",
            tooltip: "AI review passed for the current PR head."
        )
        queued.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "41f6cda123456")
        queued.mergeQueueState = "queued"
        queued.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: in queue",
            detail: "The pull request has been added to the merge queue.",
            tone: "progress", nextActor: "external",
            nextStep: "Waiting on the merge queue. Nothing is needed from you."
        )
        let recentEnqueue = ISO8601DateFormatter().string(from: Date().addingTimeInterval(-12 * 60))
        queued.mergeQueueDetail = #"{"source":"github","position":7,"state":"QUEUED","enqueued_at":"\#(recentEnqueue)","queue_url":"https://github.com/spinyfin/mono/queue/main"}"#

        // 1. Dequeued on conflict with 6 findings addressed by R1 and clean approved head (#4215 shape).
        var addressed = baseTask(id: "mp-1", name: "Dequeued after conflict with R1 finished", number: 4215)
        addressed.prMergeableState = "conflicting"
        addressed.aiReviewState = "reviewed_clean_pending"
        addressed.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal.fill",
            tooltip: "AI review passed for the current PR head."
        )
        addressed.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "a1b2c3d4e5f6")
        addressed.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.queueRejectedConflict, badgeLabel: "Queue rejected: conflict",
            statusLine: "Removed from merge queue: conflict", tooltip: "Evicted from merge queue due to a merge conflict"
        )
        let addressedContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss",
            inReviewRevisions: [
                WorkCardRevisionRollup(
                    id: "rev-1", revisionSeq: 1, name: "PR #4215 review: 6 finding(s)",
                    revisionParentPrUrl: addressed.prURL
                ),
            ],
            showsTerminalButton: true, showsMergeWhenReady: true
        )

        // 2. Clean review on current head.
        var clean = baseTask(id: "mp-2", name: "Clean review on current head", number: 4216)
        clean.aiReviewState = "reviewed_all_clear"
        clean.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal.fill",
            tooltip: "AI review passed for the current PR head."
        )
        clean.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "f0e1d2c3b4a5")

        // 3. Stale review (older head).
        var stale = baseTask(id: "mp-3", name: "Stale review on older head", number: 4217)
        stale.aiReviewState = "not_reviewed"
        stale.lastReviewedSha = "9876543abcdef"
        stale.mergeIntent = WorkMergeIntent(status: "needs_review", approvedHeadSha: "9876543abcdef",
                                            decidedHeadSha: "112233445566", detail: "New commits pushed after approval.")

        // 4. No review signal on PR (unknown fallback).
        var unknown = baseTask(id: "mp-4", name: "No review signal reported", number: 4218)
        unknown.aiReviewState = nil

        // 5. Conflict cleared automatically, head advanced, standing merge waits on AI review reservation (#4261 shape).
        var waitingReview = baseTask(id: "mp-5", name: "Conflict cleared; waiting for AI review", number: 4261)
        waitingReview.aiReviewState = "not_reviewed"
        waitingReview.lastReviewedSha = "fe5836f000000"
        waitingReview.aiReviewBadge = AIReviewBadgePresentation(
            label: "Not reviewed: latest commit", systemImage: "clock",
            tooltip: "Last reviewed fe5836f; current head 0873dc4 not reviewed"
        )
        waitingReview.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "d05ef9b000000")
        let waitingRuntime = WorkTaskRuntime(
            workItemID: waitingReview.id, executionStatus: nil, runStatus: nil, executionID: nil,
            dispatchRetryAt: nil, dispatchWaitReason: "review_reservation", dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for a review reservation"
        )
        let waitingContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", runtime: waitingRuntime,
            liveStatus: "Waiting — waiting for a review reservation",
            showsConflictClearedBadge: true,
            showsTerminalButton: true, showsMergeWhenReady: true
        )

        // 6. Long post-conflict-resolution merge gate finding (structured gate shape).
        let longFinding = """
        Review before merging: The conflict-fix result dropped tests and reverted documentation that the original PR change added to `.buildkite/steps/ci_test.py`.

        Differences:
        - Removed tests: `test_pull_request_checks_out_verified_github_merge_ref_before_bazel`, `merge_ref_has_a_stale_base`, `merge_ref_parents_are_missing`
        - Reverted docs: the comment explaining why the GitHub merge ref must be checked out before Bazel
        - Behavior change: the conflict-fix result restores the previous checkout path instead of using the verified merge ref

        Primary concern:
        The conflict-fix result undoes the original PR change's coverage for a stale or incomplete GitHub merge ref.

        Files:
        - `.buildkite/steps/ci_test.py`
        """
        var longGate = baseTask(id: "mp-6", name: "Long merge-gate finding (#4027 shape)", number: 4027)
        longGate.aiReviewState = "not_reviewed"
        longGate.mergeIntent = WorkMergeIntent(
            status: "needs_review",
            approvedHeadSha: "97039ca1234",
            decidedHeadSha: "8d2a3561234",
            detail: longFinding
        )
        longGate.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: longFinding,
            tooltip: longFinding
        )
        let longGateContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsConflictClearedBadge: true,
            showsTerminalButton: true, showsMergeWhenReady: true
        )

        // 7. Ended merge request while a review-findings revision is still running.
        var endedInFlight = baseTask(id: "mp-7", name: "Ended merge; review revision running", number: 4361)
        endedInFlight.aiReviewState = "reviewed_with_findings"
        endedInFlight.hasInProgressRevision = true
        endedInFlight.mergeIntent = WorkMergeIntent(
            status: "invalidated",
            reason: "non_remediation_revision",
            detail: "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again."
        )
        endedInFlight.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: request ended",
            detail: "The merge request ended because the automatic review asked for changes.\nNothing for you to do yet: PR #4361 review: 2 finding(s) is running; it will be re-reviewed, then request the merge again.",
            tone: "progress"
        )
        endedInFlight.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.mergePaused,
            badgeLabel: "Merge paused",
            statusLine: "Merge request paused: the automatic review asked for changes after the merge was requested.",
            tooltip: "Merge request paused: the automatic review asked for changes after the merge was requested.\nNothing for you to do yet: PR #4361 review: 2 finding(s) is running.",
            nextActor: "boss",
            nextStep: "Nothing for you to do yet: PR #4361 review: 2 finding(s) is running; it will be re-reviewed, then request the merge again.",
            popoverTitle: "Merge paused: revision in progress"
        )
        let endedInFlightContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss",
            inReviewRevisions: [
                WorkCardRevisionRollup(
                    id: "rev-4361", revisionSeq: 1, name: "PR #4361 review: 2 finding(s)",
                    revisionParentPrUrl: endedInFlight.prURL
                ),
            ],
            showsTerminalButton: true, showsMergeWhenReady: true
        )

        // 8. Ended merge request with no running revision: human re-request.
        var endedIdle = baseTask(id: "mp-8", name: "Ended merge; no revision running", number: 4362)
        endedIdle.mergeIntent = WorkMergeIntent(
            status: "invalidated",
            reason: "non_remediation_revision",
            detail: "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again."
        )
        endedIdle.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: request ended",
            detail: "The merge request ended because the automatic review asked for changes.\nReview the updated pull request, then request the merge again.",
            tone: "attention"
        )
        endedIdle.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: "Merge request ended: the automatic review asked for changes after the merge was requested.",
            tooltip: "Merge request ended: the automatic review asked for changes after the merge was requested.\nYour action: review the result, then merge again.",
            nextActor: "human",
            nextStep: "Your action: review the result, then merge again.",
            popoverTitle: "Merge blocked"
        )

        var endedBlocked = baseTask(id: "ended-blocked", name: "Ended merge; item still blocked", number: 42)
        endedBlocked.status = "blocked"
        endedBlocked.blockedReason = "owner_question"
        endedBlocked.mergeIntent = WorkMergeIntent(status: "invalidated", reason: "blocked")
        endedBlocked.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: request ended",
            detail: "The merge request ended because this item became blocked.\nRead the blocking question or failure on this card and its revision. Unblock this item after resolving that issue, then request the merge again.",
            tone: "attention"
        )
        var endedCleared = endedBlocked
        endedCleared.name = "Ended merge; blocker resolved"
        endedCleared.status = "in_review"
        endedCleared.blockedReason = nil
        endedCleared.mergePopoverStatus = WorkMergePopoverStatus(
            requestMerge: true,
            summary: "Merge: request again",
            detail: "The merge request ended because this item became blocked.\nThe blocker has since been resolved. Request the merge again when ready.",
            tone: "pending"
        )

        let defaultContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true, showsMergeWhenReady: true
        )

        // 7-9. Engine-authored statuses that name who acts next.
        var uncomparable = baseTask(id: "mp-7", name: "Automatic fix could not be compared", number: 4267)
        uncomparable.aiReviewState = "review_not_required"
        uncomparable.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: review needed",
            detail: """
            Boss could not confirm that the automatic fix kept the changes you approved.
            GitHub did not provide the full change to packages/contracts/src/lesson-plan.ts, so Boss could not compare it.
            Review these changes, then request the merge again.
            """,
            tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "request_merge"
        )
        var revising = baseTask(id: "mp-8", name: "Review findings being addressed", number: 4337)
        revising.aiReviewState = "reviewed_with_findings"
        revising.hasInProgressRevision = true
        revising.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: updating the pull request",
            detail: "Boss is updating the pull request.",
            tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you."
        )
        var checks = baseTask(id: "mp-9", name: "Merge requested; checks running", number: 4340)
        checks.aiReviewState = "reviewed_all_clear"
        checks.ciRequiredState = "in_progress"
        checks.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "0c1d2e3f4a5b")
        checks.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: waiting for checks",
            detail: "Required checks are running. The merge will continue when its requirements are met.",
            tone: "progress", nextActor: "external",
            nextStep: "Waiting on required checks. Nothing is needed from you."
        )
        var needsReview = baseTask(id: "mp-10", name: "Conflict fixed; AI review needed", number: 4341)
        needsReview.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: review needed",
            detail: "Boss fixed the merge conflict. Start AI review of the latest changes before merging.",
            tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "start_review"
        )

        var conflictRunning = baseTask(id: "mp-conflict-running", name: "Conflict fix pending", number: 4276)
        conflictRunning.prMergeableState = "conflicting"
        conflictRunning.status = "blocked"
        conflictRunning.blockedReason = "merge_conflict"
        conflictRunning.mergeQueueState = "resolving_conflicts"
        conflictRunning.mergeIntent = WorkMergeIntent(status: "active")
        conflictRunning.blockedStatusSummary = StatusReasonSummary(
            tone: "pending", summary: "Boss is resolving a merge conflict", nextActor: "boss"
        )
        conflictRunning.reviewBlockedReason = "Boss is resolving a merge conflict"
        conflictRunning.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: resolving conflicts",
            detail: "Boss is fixing the merge conflict.",
            tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you."
        )
        let conflictRunningContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true,
            showsMergeWhenReady: conflictRunning.isMergeWhenReadyEligible
        )

        var conflictFailed = baseTask(id: "mp-conflict-failed", name: "Conflict fix failed", number: 4277)
        conflictFailed.prMergeableState = "conflicting"
        conflictFailed.status = "blocked"
        conflictFailed.blockedReason = "merge_conflict"
        conflictFailed.mergeIntent = WorkMergeIntent(status: "active")
        conflictFailed.blockedStatusSummary = StatusReasonSummary(
            tone: "attention", summary: "Blocked: conflict fix failed", nextActor: "human"
        )
        conflictFailed.reviewBlockedReason = "Blocked: conflict fix failed — request merge to retry the conflict fix"
        conflictFailed.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: conflict fix failed",
            detail: "Automatic conflict fix failed (failed: product_decision_required) on “Resolve merge conflict against main”.\nRequest merge to retry the conflict fix.",
            tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "request_merge",
            retryConflictFix: true
        )
        let conflictFailedContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true,
            showsMergeWhenReady: conflictFailed.isMergeWhenReadyEligible
        )

        var conflictRetried = baseTask(id: "mp-conflict-retried", name: "Conflict fix running", number: 4278)
        conflictRetried.prMergeableState = "conflicting"
        conflictRetried.status = "blocked"
        conflictRetried.blockedReason = "merge_conflict"
        conflictRetried.mergeQueueState = "resolving_conflicts"
        conflictRetried.hasInProgressRevision = true
        conflictRetried.mergeIntent = WorkMergeIntent(status: "active")
        conflictRetried.blockedStatusSummary = StatusReasonSummary(
            tone: "pending", summary: "Boss is resolving a merge conflict", nextActor: "boss"
        )
        conflictRetried.reviewBlockedReason = "Boss is resolving a merge conflict"
        conflictRetried.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: resolving conflicts",
            detail: "Boss is fixing the merge conflict (Resolve merge conflict against main is running).",
            tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you.",
            runningRevisionID: "rev-conflict-4278"
        )
        let conflictRetriedContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true,
            showsMergeWhenReady: conflictRetried.isMergeWhenReadyEligible
        )
        return [
            ("0. In GitHub merge queue", WorkCardSnapshot.build(task: queued, context: defaultContext)),
            ("1. Findings addressed by R1 (clean head)", WorkCardSnapshot.build(task: addressed, context: addressedContext)),
            ("2. Clean review on current head", WorkCardSnapshot.build(task: clean, context: defaultContext)),
            ("3. Stale review (older head)", WorkCardSnapshot.build(task: stale, context: defaultContext)),
            ("4. No review signal (unknown)", WorkCardSnapshot.build(task: unknown, context: defaultContext)),
            ("5. Conflict cleared; waiting for AI review reservation", WorkCardSnapshot.build(task: waitingReview, context: waitingContext)),
            ("6. Long merge-gate finding (collapsed & expanded)", WorkCardSnapshot.build(task: longGate, context: longGateContext)),
            ("7. Ended merge; review revision running (not red)", WorkCardSnapshot.build(task: endedInFlight, context: endedInFlightContext)),
            ("8. Ended merge; no revision running (your move)", WorkCardSnapshot.build(task: endedIdle, context: defaultContext)),
            ("Blocker still present", WorkCardSnapshot.build(task: endedBlocked, context: defaultContext)),
            ("Blocker resolved", WorkCardSnapshot.build(task: endedCleared, context: defaultContext)),
            ("9. Waiting on you: request offered (and confirming)", WorkCardSnapshot.build(task: uncomparable, context: defaultContext)),
            ("10. Waiting on Boss", WorkCardSnapshot.build(task: revising, context: defaultContext)),
            ("11. Waiting on required checks", WorkCardSnapshot.build(task: checks, context: defaultContext)),
            ("12. Unreviewed conflict fix: start AI review", WorkCardSnapshot.build(task: needsReview, context: defaultContext)),
            ("13. Conflict fix pending; Boss is resolving", WorkCardSnapshot.build(task: conflictRunning, context: conflictRunningContext)),
            ("14. Conflict fix failed; merge retries it", WorkCardSnapshot.build(task: conflictFailed, context: conflictFailedContext)),
            ("15. Conflict fix running; show that revision", WorkCardSnapshot.build(task: conflictRetried, context: conflictRetriedContext)),
        ]
    }

    /// Real popovers fed the engine's legacy or capability-verified queue URL projection.
    private static func queueCapabilityFixtures(legacy: Bool) -> [(String, WorkCardSnapshot)] {
        [("spinyfin/mono", true), ("brianduff/isse", false)].map { repo, hasQueue in
            var task = WorkTask(
                id: repo, productID: "fixture", projectID: "project", kind: "chore",
                name: "Merge requested", description: "", status: "in_review", priority: "medium", ordinal: 0,
                prURL: "https://github.com/\(repo)/pull/291", deletedAt: nil,
                createdAt: "2026-12-12T12:00:00Z", updatedAt: "2026-12-12T12:00:00Z"
            )
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.aiReviewState = "reviewed_all_clear"
            task.reviewRequiredState = "approved"
            task.mergeIntent = WorkMergeIntent(status: "active")
            if legacy || hasQueue {
                task.mergeQueueDetail = #"{"source":"github","queue_url":"https://github.com/\#(repo)/queue/main"}"#
            }
            return ("\(repo) — \(hasQueue ? "merge queue enabled" : "no merge queue")",
                    WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                        column: .review, projectName: repo, showsMergeWhenReady: true
                    )))
        }
    }

    static func startMergePopover(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let blockerState = CommandLine.arguments.first { $0.hasPrefix("--capture-ended-blocker=") }
            .map { String($0.dropFirst("--capture-ended-blocker=".count)) }
        let capabilityState = CommandLine.arguments.first { $0.hasPrefix("--capture-queue-capability=") }
            .map { String($0.dropFirst("--capture-queue-capability=".count)) }
        var fixtures = capabilityState.map { queueCapabilityFixtures(legacy: $0 == "before") } ?? mergePopoverFixtures()
        let statusFile = CommandLine.arguments.first { $0.hasPrefix("--capture-merge-status-file=") }
            .map { String($0.dropFirst("--capture-merge-status-file=".count)) }
        if let statusFile {
            do {
                let payload = try JSONSerialization.jsonObject(with: Data(contentsOf: URL(fileURLWithPath: statusFile)))
                guard let rows = payload as? [[String: Any]], !rows.isEmpty else {
                    throw CocoaError(.fileReadCorruptFile)
                }
                fixtures = try rows.enumerated().map { index, row in
                    guard let status = WorkMergePopoverStatus.parse(row) else {
                        throw CocoaError(.fileReadCorruptFile)
                    }
                    var task = WorkTask(
                        id: "merge-copy-\(index)", productID: "fixture", projectID: nil, kind: "chore",
                        name: status.summary, description: "", status: "in_review", priority: "medium",
                        ordinal: nil, prURL: "https://github.com/example/repo/pull/42",
                        deletedAt: nil, createdAt: "", updatedAt: ""
                    )
                    task.mergePopoverStatus = status
                    return (status.summary, WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review)))
                }
            } catch {
                fputs("merge status fixture failed: \(error)\n", stderr)
                exit(1)
            }
        }
        let queuedOnly = CommandLine.arguments.contains("--capture-queued-only")
        let selected = queuedOnly ? Array(fixtures.prefix(1)) : fixtures
        let items = selected.filter { heading, _ in
            guard let blockerState else { return true }
            return heading == (blockerState == "resolved" ? "Blocker resolved" : "Blocker still present")
        }
        let captureHeight: CGFloat = statusFile != nil ? CGFloat(fixtures.count * 300 + 100) : queuedOnly ? 480 : capabilityState != nil ? 620 : blockerState == nil ? 4600 : 430
        let view = VStack(alignment: .leading, spacing: 18) {
            Text("Kanban card & Merge status popover review states").font(.title2.bold())
            ForEach(Array(items.enumerated()), id: \.offset) { index, pair in
                let (heading, snap) = pair
                let mergeStatus = snap.statuses.first { $0.id == .merge }!
                let mergeActions = WorkMergeActionHandlers(
                    startReview: {},
                    requestMerge: snap.showsMergeWhenReady ? {} : nil,
                    openRunningRevision: mergeStatus.runningRevisionID != nil ? {} : nil
                )
                HStack(alignment: .top, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(heading).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        WorkBoardCardView(snapshot: snap, onOpenTerminal: {}, onMergeWhenReady: {})
                            .frame(width: 310)
                    }
                    WorkCardStatusPopoverContent(status: mergeStatus, mergeActions: mergeActions)
                        .background(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(Color(nsColor: .controlBackgroundColor))
                                .overlay(
                                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                                )
                        )
                        .padding(.top, 20)
                    if statusFile == nil && capabilityState == nil && (index == 6 || mergeStatus.mergeAction == .requestMerge) {
                        WorkCardStatusPopoverContent(
                            status: mergeStatus, detailsExpanded: true,
                            mergeActions: mergeActions, confirmingMergeRequest: true
                        )
                            .background(
                                RoundedRectangle(cornerRadius: 10, style: .continuous)
                                    .fill(Color(nsColor: .controlBackgroundColor))
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                                            .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                                    )
                            )
                            .padding(.top, 20)
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1280, height: captureHeight, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1280, height: captureHeight),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Merge popover capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// AI Review card with two named review-batch workers, rendered next to
    /// the worker popover that lists them as repeated single-worker blocks.
    static func startWorkerPopover(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        func worker(_ name: String, _ kind: String, stage: String? = nil) -> WorkCardAttachedWorker {
            WorkCardAttachedWorkers.present(WorkerLiveState(
                name: name, slotId: 1, runId: name, model: "gpt-6-astra",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
                activity: .working, liveStatus: "Reading the diff", liveStatusAt: nil,
                recoveryStatus: nil, tmuxHosted: true, reviewStage: stage,
                executionKind: kind, pool: kind == "pr_review" ? "review" : "main"
            ), resolvingConflict: false)
        }
        let groups: [(String, [WorkCardAttachedWorker])] = [
            ("Single worker", [worker("Barclay", "task_implementation")]),
            ("Review batch", [worker("Chekov", "pr_review", stage: "reviewers"),
                              worker("Seven", "pr_review", stage: "reviewers"),
                              worker("Spock", "pr_review", stage: "consolidation")]),
            ("Unknown kind", [worker("Nog", "future_kind")])
        ]
        let view = HStack(alignment: .top, spacing: 24) {
            ForEach(groups.indices, id: \.self) { index in
                VStack(alignment: .leading, spacing: 12) {
                    Text(groups[index].0).font(.title2.bold())
                    let status = WorkCardStatus(id: .worker, tone: .progress,
                                                symbol: "person.crop.circle", summary: "Workers")
                    WorkCardStatusPopoverContent(status: {
                        var result = status
                        result.attachedWorkers = groups[index].1
                        return result
                    }(), onFocusAgent: { _ in })
                        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 10))
                }
                .frame(width: 340, alignment: .topLeading)
            }
        }
        .padding(24)
        .frame(width: 1116, height: 640, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1116, height: 640),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Worker popover capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    static func startWaitReasons(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }

        // 1. Review card whose findings revision is blocked on a mergeable PR.
        var depTask = WorkTask(
            id: "wr-1", productID: "fixture", projectID: "project", kind: "chore",
            name: "Rebase PR onto main", description: "", status: "in_review",
            priority: "medium", ordinal: 1,
            prURL: "https://github.com/brianduff/isse/pull/260",
            deletedAt: nil, createdAt: "2026-12-04T12:00:00Z", updatedAt: "2026-12-04T12:00:00Z"
        )
        depTask.shortID = 260
        depTask.ciRequiredState = "success"
        depTask.prMergeableState = "conflicting"
        depTask.aiReviewState = "reviewed_all_clear"
        depTask.hasInProgressRevision = true
        depTask.inRevisionBlockedOnly = true
        depTask.inProgressRevisionStatus = StatusReasonSummary(
            tone: "pending",
            summary: "Waiting on mono#4339 'Check design_investigation_model in effort compatibility test': ready to merge (your move)",
            detail: "'Fix review findings' waits on mono#4339 'Check design_investigation_model in effort compatibility test'",
            blockers: [
                WaitBlockerRef(
                    workItemID: "task_dep_4339",
                    productID: "fixture",
                    shortID: 4339,
                    title: "Check design_investigation_model in effort compatibility test",
                    status: "in_review",
                    prURL: "https://github.com/spinyfin/mono/pull/4339",
                    prLabel: "mono#4339",
                    stateLabel: "ready to merge",
                    nextActor: "human"
                ),
            ],
            waitChain: [
                WaitBlockerRef(
                    workItemID: "task_findings",
                    productID: "fixture",
                    title: "Fix review findings",
                    status: "blocked",
                    stateLabel: "waiting on dependency"
                ),
                WaitBlockerRef(
                    workItemID: "task_dep_4339",
                    productID: "fixture",
                    shortID: 4339,
                    title: "Check design_investigation_model in effort compatibility test",
                    status: "in_review",
                    prURL: "https://github.com/spinyfin/mono/pull/4339",
                    prLabel: "mono#4339",
                    stateLabel: "ready to merge",
                    nextActor: "human"
                ),
            ],
            nextActor: "human"
        )
        let depSnap = WorkCardSnapshot.build(
            task: depTask,
            context: WorkCardSnapshotContext(column: .review, projectName: "Isse", showsTerminalButton: true)
        )
        let depRevStatus = depSnap.statuses.first { $0.id == .revision }!

        // 2. PR waiting for a review reservation (review pool full).
        var resTask = WorkTask(
            id: "wr-2", productID: "fixture", projectID: "project", kind: "chore",
            name: "Emit metrics for review admission", description: "", status: "in_review",
            priority: "medium", ordinal: 2,
            prURL: "https://github.com/spinyfin/mono/pull/4301",
            deletedAt: nil, createdAt: "2026-12-04T12:00:00Z", updatedAt: "2026-12-04T12:00:00Z"
        )
        resTask.shortID = 4301
        resTask.ciRequiredState = "success"
        resTask.prMergeableState = "mergeable"
        resTask.aiReviewState = "not_reviewed"
        resTask.reviewRequiredState = "unknown"
        let resRuntime = WorkTaskRuntime(
            workItemID: resTask.id,
            executionStatus: "waiting_review",
            runStatus: nil,
            executionID: "exec_res",
            dispatchRetryAt: nil,
            dispatchWaitReason: "review_reservation",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for a review reservation (review pool full)"
        )
        let resLive = WorkCardLiveStatus.resolve(task: resTask, column: .review, runtime: resRuntime, liveState: nil)
        let resSnap = WorkCardSnapshot.build(
            task: resTask,
            context: WorkCardSnapshotContext(
                column: .review, projectName: "Boss", runtime: resRuntime, liveStatus: resLive, showsTerminalButton: true
            )
        )
        let resReviewStatus = resSnap.statuses.first { $0.id == .aiReview }!
        let resMergeStatus = resSnap.statuses.first { $0.id == .merge }!

        // 3. Blocked revision with genuinely unknown reason.
        var unkTask = WorkTask(
            id: "wr-3", productID: "fixture", projectID: "project", kind: "chore",
            name: "Unclassified blocked revision", description: "", status: "in_review",
            priority: "medium", ordinal: 3,
            prURL: "https://github.com/spinyfin/mono/pull/4302",
            deletedAt: nil, createdAt: "2026-12-04T12:00:00Z", updatedAt: "2026-12-04T12:00:00Z"
        )
        unkTask.shortID = 4302
        unkTask.ciRequiredState = "success"
        unkTask.prMergeableState = "mergeable"
        unkTask.aiReviewState = "reviewed_all_clear"
        unkTask.hasInProgressRevision = true
        unkTask.inRevisionBlockedOnly = true
        unkTask.inProgressRevisionStatus = StatusReasonSummary(
            tone: "pending",
            summary: "blocked — reason unknown",
            reasonUnknown: true
        )
        let unkSnap = WorkCardSnapshot.build(
            task: unkTask,
            context: WorkCardSnapshotContext(column: .review, projectName: "Boss", showsTerminalButton: true)
        )
        let unkRevStatus = unkSnap.statuses.first { $0.id == .revision }!

        // 4. Waiting for main to pass a failing check (held PR card + CI & Revision popovers).
        var mainRedTask = WorkTask(
            id: "wr-4", productID: "fixture", projectID: "project", kind: "chore",
            name: "Add telemetry for merge retries", description: "", status: "blocked",
            priority: "medium", ordinal: 4,
            prURL: "https://github.com/spinyfin/mono/pull/4852",
            deletedAt: nil, createdAt: "2026-12-14T01:00:00Z", updatedAt: "2026-12-14T01:00:00Z"
        )
        mainRedTask.shortID = 4852
        mainRedTask.blockedReason = "waiting_main_ci"
        mainRedTask.blockedDetail = "main red: bazel-build-test"
        mainRedTask.ciRequiredState = "fail"
        mainRedTask.prMergeableState = "mergeable"
        mainRedTask.aiReviewState = "reviewed_all_clear"
        mainRedTask.blockedStatusSummary = StatusReasonSummary(
            tone: "pending",
            summary: "waiting for main to pass bazel-build-test",
            detail: "main red: bazel-build-test on 98d12bff94ab",
            nextActor: "external",
            linkURL: "https://buildkite.com/spinyfin/mono/builds/36089",
            linkLabel: "Failing main build (bazel-build-test)"
        )
        let mainRedSnap = WorkCardSnapshot.build(
            task: mainRedTask,
            context: WorkCardSnapshotContext(column: .review, projectName: "Boss", showsTerminalButton: true)
        )
        let mainRedCiStatus = mainRedSnap.statuses.first { $0.id == .ci }!

        var mainRedParent = WorkTask(
            id: "wr-5", productID: "fixture", projectID: "project", kind: "chore",
            name: "Index CI remediation observations", description: "", status: "in_review",
            priority: "medium", ordinal: 5,
            prURL: "https://github.com/spinyfin/mono/pull/4849",
            deletedAt: nil, createdAt: "2026-12-14T01:00:00Z", updatedAt: "2026-12-14T01:00:00Z"
        )
        mainRedParent.shortID = 4849
        mainRedParent.ciRequiredState = "fail"
        mainRedParent.prMergeableState = "mergeable"
        mainRedParent.hasInProgressRevision = true
        mainRedParent.hasInProgressCiFixRevision = true
        mainRedParent.inRevisionBlockedOnly = true
        mainRedParent.inProgressRevisionStatus = mainRedTask.blockedStatusSummary
        let mainRedParentSnap = WorkCardSnapshot.build(
            task: mainRedParent,
            context: WorkCardSnapshotContext(column: .review, projectName: "Boss", showsTerminalButton: true)
        )
        let mainRedRevStatus = mainRedParentSnap.statuses.first { $0.id == .revision }!

        func popoverBox(_ status: WorkCardStatus, onRevealRevision: (() -> Void)? = nil) -> some View {
            WorkCardStatusPopoverContent(status: status, onRevealRevision: onRevealRevision)
                .background(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(Color(nsColor: .controlBackgroundColor))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                        )
                )
        }

        let view = VStack(alignment: .leading, spacing: 20) {
            Text("Specific wait & block reasons — cards and popovers").font(.title2.bold())

            HStack(alignment: .top, spacing: 20) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("1. Dependency-blocked revision").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    WorkBoardCardView(snapshot: depSnap, onOpenTerminal: {})
                        .frame(width: 310)
                }
                popoverBox(depRevStatus, onRevealRevision: {})
                    .padding(.top, 20)
            }

            HStack(alignment: .top, spacing: 20) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("2. Review reservation wait (card + AI review & Merge popovers)")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    WorkBoardCardView(snapshot: resSnap, onOpenTerminal: {})
                        .frame(width: 310)
                }
                popoverBox(resReviewStatus)
                    .padding(.top, 20)
                popoverBox(resMergeStatus)
                    .padding(.top, 20)
            }

            HStack(alignment: .top, spacing: 20) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("3. Genuinely unknown block reason").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    WorkBoardCardView(snapshot: unkSnap, onOpenTerminal: {})
                        .frame(width: 310)
                }
                popoverBox(unkRevStatus, onRevealRevision: {})
                    .padding(.top, 20)
            }

            HStack(alignment: .top, spacing: 20) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("4. Waiting for main CI (card + CI & Revision popovers)")
                        .font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    WorkBoardCardView(snapshot: mainRedSnap, onOpenTerminal: {})
                        .frame(width: 310)
                }
                popoverBox(mainRedCiStatus)
                    .padding(.top, 20)
                popoverBox(mainRedRevStatus, onRevealRevision: {})
                    .padding(.top, 20)
            }

            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1060, height: 960, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1060, height: 960),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Wait reasons capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    static func startCiExhaustedPopover(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }

        func exhaustedTask(
            id: String, name: String, status: String, liveFix: Bool, revisionSummary: String?
        ) -> WorkTask {
            var task = WorkTask(
                id: id, productID: "fixture", projectID: "project", kind: "chore",
                name: name, description: "", status: status,
                priority: "medium", ordinal: 1,
                prURL: "https://github.com/spinyfin/mono/pull/4299",
                deletedAt: nil, createdAt: "2026-12-05T12:00:00Z", updatedAt: "2026-12-05T12:00:00Z"
            )
            task.shortID = 4299
            task.blockedReason = "ci_failure_exhausted"
            task.ciRequiredState = "fail"
            task.ciRequiredDetail = #"[{"name":"buildkite/mono/bazel-build-test","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/42"}]"#
            task.hasInProgressCiFixRevision = liveFix
            task.hasInProgressRevision = liveFix
            if let revisionSummary {
                task.inProgressRevisionStatus = StatusReasonSummary(tone: "progress", summary: revisionSummary)
            }
            return task
        }

        let badge = CiFailureBadge(state: .exhausted, attemptsUsed: 3, budget: 3)
        let grantedBadge = CiFailureBadge(state: .exhausted, attemptsUsed: 4, budget: 3, attemptsGranted: 1)
        var context = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true
        )
        context.ciFailureBadge = badge
        var grantedContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true
        )
        grantedContext.ciFailureBadge = grantedBadge

        let enabled = WorkCardSnapshot.build(
            task: exhaustedTask(id: "ci-try-enabled", name: "CI repair exhausted", status: "blocked", liveFix: false, revisionSummary: nil),
            context: context
        )
        let live = WorkCardSnapshot.build(
            task: exhaustedTask(
                id: "ci-try-live", name: "Granted extra attempt running", status: "in_review",
                liveFix: true, revisionSummary: "CI-fix revision is queued"
            ),
            context: grantedContext
        )
        let merged = WorkCardSnapshot.build(
            task: exhaustedTask(id: "ci-try-merged", name: "PR already merged", status: "done", liveFix: false, revisionSummary: nil),
            context: context
        )

        func popoverBox(_ status: WorkCardStatus) -> some View {
            WorkCardStatusPopoverContent(status: status)
                .background(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(Color(nsColor: .controlBackgroundColor))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                        )
                )
        }

        let items: [(String, WorkCardSnapshot)] = [
            ("1. Try again (automatic repair exhausted)", enabled),
            ("2. Disabled: CI-fix revision already queued", live),
            ("3. Disabled: pull request has merged", merged),
        ]
        let view = VStack(alignment: .leading, spacing: 18) {
            Text("CI popover — Try again after automatic repair is exhausted").font(.title2.bold())
            ForEach(Array(items.enumerated()), id: \.offset) { _, pair in
                let (heading, snap) = pair
                let ciStatus = snap.statuses.first { $0.id == .ci }!
                HStack(alignment: .top, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(heading).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        WorkBoardCardView(snapshot: snap, onOpenTerminal: {})
                            .frame(width: 310)
                    }
                    popoverBox(ciStatus)
                        .padding(.top, 20)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1140, height: 920, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1140, height: 920),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("CI exhausted popover capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// Quiet, isolated fixture for `--capture-reveal-state=ai-review-cycle-limit-popover --capture-to`.
    /// Shows the Start review button, in-flight disabled state, plain-language error, and queued state.
    static func startAIReviewCycleLimitPopover(path: String, focusMode: Bool = false) {
        func cycleLimitTask(id: String, name: String) -> WorkTask {
            var task = WorkTask(
                id: id, productID: "fixture", projectID: "project", kind: "task",
                name: name, description: "", status: "in_review",
                priority: "medium", ordinal: 0,
                prURL: "https://github.com/spinyfin/mono/pull/4483",
                deletedAt: nil, createdAt: "2026-12-09T12:00:00Z", updatedAt: "2026-12-09T12:00:00Z"
            )
            if focusMode {
                task.mergePopoverStatus = WorkMergePopoverStatus.parse([
                    "summary": "Merge: waiting for AI review",
                    "detail": "Start AI review explicitly to review this pull request outside the focus set.",
                    "tone": "attention", "next_actor": "human",
                    "next_step": "Waiting on you.", "action": "start_review",
                ])
                return task
            }
            task.shortID = 4483
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.aiReviewState = "review_not_required"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: cycle limit reached",
                systemImage: "exclamationmark.circle",
                tooltip: "Automatic review stopped at the cycle limit. This head is not cleared by AI review. Start a review explicitly to review this head; no automatic review is queued.\nLast reviewed 1a2b3c4 on 2026-12-09 18:00 UTC: 2 findings.\nCurrent head 9f8e7d6 differs from the reviewed commit.\nFindings revision: R2 (Review).",
                skipGateOutcome: "skipped_cycle_cap"
            )
            return task
        }

        let ready = WorkCardSnapshot.build(
            task: cycleLimitTask(id: "ai-rev-ready", name: "Cycle limit reached"),
            context: WorkCardSnapshotContext(column: .review, projectName: "Boss", showsTerminalButton: true)
        )
        let pending = WorkCardSnapshot.build(
            task: cycleLimitTask(id: "ai-rev-pending", name: "Starting review"),
            context: WorkCardSnapshotContext(
                column: .review, projectName: "Boss",
                aiReviewStartInFlight: true, showsTerminalButton: true
            )
        )
        let errored = WorkCardSnapshot.build(
            task: cycleLimitTask(id: "ai-rev-error", name: "Closed PR error"),
            context: WorkCardSnapshotContext(
                column: .review, projectName: "Boss",
                aiReviewStartError: "Could not start review: this pull request is closed. Reopen the pull request if you still want it reviewed.",
                showsTerminalButton: true
            )
        )
        let queued = WorkCardSnapshot.build(
            task: cycleLimitTask(id: "ai-rev-queued", name: "Review queued"),
            context: WorkCardSnapshotContext(
                column: .review, projectName: "Boss",
                aiReviewStartQueued: true, showsTerminalButton: true
            )
        )

        func popoverBox(_ status: WorkCardStatus) -> some View {
            WorkCardStatusPopoverContent(status: status, mergeActions: WorkMergeActionHandlers(startReview: {}))
                .background(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(Color(nsColor: .controlBackgroundColor))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                        )
                )
        }

        let items: [(String, WorkCardSnapshot)] = [
            ("1. Cycle limit reached — Start review button + trimmed text", ready),
            ("2. In flight — Starting review… disabled", pending),
            ("3. Failure — plain-language error", errored),
            ("4. Queued — Start review replaced by queued state", queued),
        ]
        let view = VStack(alignment: .leading, spacing: 18) {
            Text(focusMode ? "Focus-mode merge popover — Start AI review" : "AI review cycle-limit popover — Start review action").font(.title2.bold())
            ForEach(Array((focusMode ? Array(items.prefix(3)) : items).enumerated()), id: \.offset) { index, pair in
                let (heading, snap) = pair
                let reviewStatus = snap.statuses.first { $0.id == (focusMode ? .merge : .aiReview) }!
                HStack(alignment: .top, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(focusMode ? ["Ready", "Request pending", "Request failed"][index] : heading).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        WorkBoardCardView(snapshot: snap, onOpenTerminal: {})
                            .frame(width: 310)
                    }
                    popoverBox(reviewStatus)
                        .padding(.top, 20)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1140, height: 1180, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1140, height: 1180),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("AI review cycle-limit popover capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// Quiet fixture for `--capture-reveal-state=kiro-throttle-wait --capture-to`.
    static func startKiroThrottleWait(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let cards: [(String, WorkCardSnapshot)] = [
            ("Before: throttled worker still labelled working",
             snapshot(6, liveStatus: "Editing files")),
            ("After: waiting on Kiro rate limit",
             snapshot(6, liveStatus: "Editing files",
                      recoveryStatus: "waiting on Kiro rate limit; resumes automatically after 04:01 UTC")),
            ("After: in-place resume",
             snapshot(6, liveStatus: "Editing files",
                      recoveryStatus: "resuming after Kiro rate limit (attempt 1/3)")),
        ]
        let view = VStack(alignment: .leading, spacing: 20) {
            Text("Kiro throttle wait on the worker card").font(.title2.bold())
            HStack(alignment: .top, spacing: 16) {
                ForEach(Array(cards.enumerated()), id: \.offset) { _, item in
                    VStack(alignment: .leading, spacing: 8) {
                        Text(item.0).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        WorkBoardCardView(snapshot: item.1, onFocusAgent: { _ in }, onOpenTerminal: {})
                            .frame(width: 280)
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 980, height: 420, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 980, height: 420),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Kiro throttle wait capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// Quiet, isolated fixture for `--capture-reveal-state=unmet-prerequisites --capture-to`:
    /// renders every card status variant (backlog with 1 and 2 unmet prerequisites,
    /// parked, queued, blocked, and all prerequisites done) plus the unmet-prerequisites
    /// popover in a single app launch.
    static func startUnmetPrerequisites(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }

        let prereqInReview = WaitBlockerRef(
            workItemID: "task_prereq_1", productID: "fixture", shortID: 488,
            kind: "task", title: "Add schema migration", status: "in_review",
            prURL: "https://github.com/spinyfin/mono/pull/4120",
            prLabel: "mono#4120", stateLabel: "in review"
        )
        let prereqInProgress = WaitBlockerRef(
            workItemID: "task_prereq_2", productID: "fixture", shortID: 492,
            kind: "task", title: "Backfill storage indexes", status: "active",
            stateLabel: "in progress"
        )

        func makeCard(
            id: String, name: String, kind: String = "chore", status: String = "todo",
            autostart: Bool = false, effort: String? = "small", shortID: Int,
            blockedReason: String? = nil, lastStatusActor: String = "human",
            projectID: String? = nil, unmetPrerequisites: [WaitBlockerRef] = []
        ) -> WorkTask {
            var task = WorkTask(
                id: id, productID: "fixture", projectID: projectID, kind: kind,
                name: name, description: "", status: status, priority: "medium",
                ordinal: shortID, prURL: nil, deletedAt: nil,
                createdAt: "2026-12-14T12:00:00Z", updatedAt: "2026-12-14T12:00:00Z"
            )
            task.lastStatusActor = lastStatusActor
            task.autostart = autostart
            task.blockedReason = blockedReason
            task.effortLevel = effort
            task.shortID = shortID
            task.unmetPrerequisites = unmetPrerequisites
            return task
        }

        let backlogOne = WorkCardSnapshot.build(
            task: makeCard(
                id: "dep-backlog-1", name: "Migrate legacy audit rows", shortID: 501,
                unmetPrerequisites: [prereqInReview]
            ),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        let backlogTwo = WorkCardSnapshot.build(
            task: makeCard(
                id: "dep-backlog-2", name: "Remove compatibility shim", effort: "medium", shortID: 502,
                unmetPrerequisites: [prereqInReview, prereqInProgress]
            ),
            context: WorkCardSnapshotContext(column: .backlog)
        )
        var parkedTask = makeCard(
            id: "dep-parked", name: "Backfill search telemetry", shortID: 503,
            unmetPrerequisites: [prereqInReview]
        )
        parkedTask.parkedAt = "1765700000"
        parkedTask.parkedBy = "human"
        parkedTask.parkedReason = "waiting for Q1 rollout"
        parkedTask.parkedVia = "direct"
        let parked = WorkCardSnapshot.build(
            task: parkedTask,
            context: WorkCardSnapshotContext(
                column: .backlog,
                parked: ParkedChipPresentation(
                    text: "Parked · 2 hr. ago · waiting for Q1 rollout",
                    tooltip: "Parked · 2 hr. ago · waiting for Q1 rollout",
                    finishingCurrentRun: false
                )
            )
        )
        let queued = WorkCardSnapshot.build(
            task: makeCard(
                id: "dep-queued", name: "Enable strict schema checks",
                kind: "project_task", status: "todo", autostart: true, shortID: 504, projectID: "proj-1",
                unmetPrerequisites: [prereqInReview]
            ),
            context: WorkCardSnapshotContext(
                column: .doing,
                projectName: "Storage",
                liveStatus: "Queued"
            )
        )
        var blockedTask = makeCard(
            id: "dep-blocked", name: "Deploy worker cutover",
            kind: "project_task", status: "blocked", autostart: true, shortID: 505,
            blockedReason: "dependency", lastStatusActor: "engine", projectID: "proj-1",
            unmetPrerequisites: [prereqInReview]
        )
        blockedTask.reviewCardSummary = "Waiting on prerequisites"
        blockedTask.blockedStatusSummary = StatusReasonSummary(
            tone: "pending",
            summary: "Waiting for Add schema migration — mono#4120 (in review, dependency)",
            detail: "Add schema migration — mono#4120 (in review)",
            blockers: [prereqInReview]
        )
        let blocked = WorkCardSnapshot.build(
            task: blockedTask,
            context: WorkCardSnapshotContext(
                column: .backlog,
                projectName: "Storage",
                blockedBy: "Add schema migration",
                isAutoBlocked: true,
                gatingPrereqs: [
                    WorkDependencyRow(id: "task_prereq_1", title: "Add schema migration", status: "in_review", kind: .chore)
                ]
            )
        )
        let satisfied = WorkCardSnapshot.build(
            task: makeCard(id: "dep-done", name: "Clean up old migration flag", shortID: 506),
            context: WorkCardSnapshotContext(column: .backlog)
        )

        func popoverBox(_ prereqs: [WaitBlockerRef]) -> some View {
            UnmetPrerequisitesPopover(prerequisites: prereqs)
                .background(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(Color(nsColor: .controlBackgroundColor))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                        )
                )
        }

        let cards: [(String, WorkCardSnapshot)] = [
            ("1. Backlog (1 unmet prereq — in review)", backlogOne),
            ("2. Backlog (2 unmet prereqs)", backlogTwo),
            ("3. Parked (1 unmet prereq)", parked),
            ("4. Queued (1 unmet prereq)", queued),
            ("5. Blocked (unchanged)", blocked),
            ("6. Backlog (all prereqs done)", satisfied),
        ]
        let view = VStack(alignment: .leading, spacing: 18) {
            Text("Kanban cards — unmet prerequisite indicator variants").font(.title2.bold())
            ForEach(0..<2) { row in
                HStack(alignment: .top, spacing: 20) {
                    ForEach(0..<3) { col in
                        let (heading, snap) = cards[row * 3 + col]
                        VStack(alignment: .leading, spacing: 6) {
                            Text(heading).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                            WorkBoardCardView(snapshot: snap)
                                .frame(width: 310)
                        }
                    }
                }
            }
            HStack(alignment: .top, spacing: 24) {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Popover (1 unmet prerequisite)").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    popoverBox([prereqInReview])
                }
                VStack(alignment: .leading, spacing: 6) {
                    Text("Popover (2 unmet prerequisites)").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    popoverBox([prereqInReview, prereqInProgress])
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1020, height: 740, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1020, height: 740),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Unmet prerequisites capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
