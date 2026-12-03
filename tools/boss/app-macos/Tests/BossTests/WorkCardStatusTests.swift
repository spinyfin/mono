import XCTest
import SwiftUI
@testable import Boss

@MainActor
final class WorkCardStatusTests: XCTestCase {
    func testStatusPalette() {
        XCTAssertEqual(WorkCardStatus.Tone.good.color, .green)
        XCTAssertEqual(WorkCardStatus.Tone.progress.color, .blue)
        XCTAssertEqual(WorkCardStatus.Tone.attention.color, .red)
        XCTAssertEqual(WorkCardStatus.Tone.neutral.color, .secondary)
    }

    private func task(kind: String = "chore") -> WorkTask {
        WorkTask(id: "status-card", productID: "fixture", projectID: nil, kind: kind,
                 name: "Card", description: "", status: "in_review", priority: "medium", ordinal: nil,
                 prURL: "https://github.com/example/repo/pull/42", deletedAt: nil,
                 createdAt: "2026-12-03", updatedAt: "2026-12-03")
    }

    private func status(_ task: WorkTask, _ kind: WorkCardStatus.Kind,
                        context: WorkCardSnapshotContext = .init(column: .review)) -> WorkCardStatus {
        WorkCardSnapshot.build(task: task, context: context).statuses.first { $0.id == kind }!
    }

    func testFixedOrderAndNoPRNeutralStates() {
        var task = task()
        task.prURL = nil
        // Stray cached state must not turn a card without a PR green.
        task.aiReviewState = "reviewed_all_clear"
        task.ciRequiredState = "success"
        task.prMergeableState = "mergeable"
        let statuses = WorkCardSnapshot.build(task: task, context: .init(column: .backlog)).statuses
        XCTAssertEqual(statuses.map(\.id), [.ci, .aiReview, .merge, .worker, .revision])
        XCTAssertTrue(statuses.allSatisfy { $0.tone == .neutral })
        XCTAssertTrue(statuses.allSatisfy { $0.link == nil })
    }

    func testCIStatesAndStructuredCheckSummary() {
        var task = task()
        let cases: [(String?, WorkCardStatus.Tone)] = [
            (nil, .neutral), ("unknown", .neutral), ("future_state", .neutral),
            ("success", .good), ("fail", .neutral), ("in_progress", .progress)
        ]
        for (raw, tone) in cases {
            task.ciRequiredState = raw
            XCTAssertEqual(status(task, .ci).tone, tone, raw ?? "nil")
        }
        task.ciRequiredDetail = #"[{"name":"Swift","conclusion":"FAILURE"},{"name":"Rust"}]"#
        XCTAssertEqual(status(task, .ci).detail, "Swift: FAILURE\nRust")
        XCTAssertEqual(status(task, .ci).link?.absoluteString, "https://github.com/example/repo/pull/42/checks")
        task.ciRequiredDetail = "invalid JSON"
        XCTAssertEqual(status(task, .ci).detail, status(task, .ci).summary)
        task.ciRequiredState = "fail"
        let repairing = WorkCardSnapshotContext(column: .review,
            ciFailureBadge: CiFailureBadge(state: .inFlight, attemptsUsed: 1, budget: 3))
        XCTAssertEqual(status(task, .ci, context: repairing).tone, .pending) 
        let stopped = WorkCardSnapshotContext(column: .review, ciRepairStatus: "failed")
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .attention)
        task.blockedReason = "ci_failure_exhausted"
        XCTAssertEqual(status(task, .ci, context: repairing).tone, .attention)

    }

    func testQueuePositionAndCIRejectionAreNotDuplicateMergeFailures() {
        var task = task()
        task.mergeQueueState = "queued"
        task.mergeQueueDetail = #"{"position":1,"state":"AWAITING_CHECKS"}"#
        XCTAssertEqual(status(task, .merge).position, 1)
        XCTAssertTrue(status(task, .merge).summary.contains("position 1"))
        task.mergeQueueState = nil
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "CI failed", tooltip: "Build failed")
        task.ciRequiredDetail = #"[{"name":"merge-group","conclusion":"FAILURE","target_url":"https://buildkite.com/example/builds/1"}]"#
        XCTAssertEqual(status(task, .merge).tone, .neutral)
        XCTAssertEqual(status(task, .ci).tone, .neutral)
        XCTAssertEqual(status(task, .ci).builds.first?.url.absoluteString, "https://buildkite.com/example/builds/1")
        task.mergeBlockingState?.kind = MergeBlockingKind.queueRejected
        XCTAssertEqual(status(task, .merge).tone, .attention)
        XCTAssertEqual(status(task, .merge).symbol, "nosign")
        task.mergeIntent = WorkMergeIntent(status: "active")
        XCTAssertEqual(status(task, .merge).tone, .progress)
    }

    func testDocumentLinksDoNotInventPRChecks() {
        var task = task()
        task.prURL = "https://example.com/design.md"
        task.ciRequiredState = "success"
        XCTAssertEqual(status(task, .ci).tone, .neutral)
        XCTAssertNil(status(task, .ci).link)
        task.prURL = "https://github.com/example/repo/pull/42?tab=checks"
        XCTAssertEqual(status(task, .ci).link?.absoluteString, "https://github.com/example/repo/pull/42/checks")
    }

    func testEveryAIReviewWireState() {
        var task = task()
        let cases: [(String?, WorkCardStatus.Tone, String)] = [
            (nil, .neutral, "not started"), ("not_reviewed", .neutral, "not reviewed"),
            ("review_not_required", .neutral, "none scheduled"),
            ("review_queued", .progress, "queued"), ("reviewing", .progress, "running"),
            ("reviewed_with_findings", .pending, "findings"),
            ("reviewed_all_clear", .good, "clean"), ("reviewed_clean_pending", .good, "clean"),
            ("future_state", .neutral, "not started")
        ]
        for (raw, tone, summary) in cases {
            task.aiReviewState = raw
            let review = status(task, .aiReview)
            XCTAssertEqual(review.tone, tone, raw ?? "nil")
            XCTAssertTrue(review.summary.contains(summary))
        }
    }

    func testReviewDoesNotInferStalenessOrCountsFromProse() {
        var task = task()
        task.aiReviewState = "not_reviewed"
        task.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 12 findings", systemImage: "checkmark.seal",
            tooltip: "Last reviewed older-head; current head newer-head"
        )
        XCTAssertEqual(status(task, .aiReview).tone, .neutral)
        task.aiReviewState = "reviewed_with_findings"
        XCTAssertTrue(status(task, .aiReview).detail.contains("count is not supplied"))
        task.hasInProgressRevision = true
        XCTAssertEqual(status(task, .aiReview).tone, .pending)
        task.inRevisionBlockedOnly = true
        XCTAssertEqual(status(task, .aiReview).tone, .pending)
    }

    func testCleanReviewStaysGreenWhenOtherReadinessChecksFail() {
        var task = task()
        task.aiReviewState = "reviewed_clean_pending"
        task.ciRequiredState = "fail"
        task.prMergeableState = "conflicting"
        task.hasInProgressRevision = true
        XCTAssertEqual(status(task, .aiReview).tone, .good)
        XCTAssertEqual(status(task, .ci).tone, .neutral)
        XCTAssertEqual(status(task, .merge).tone, .attention)
    }

    func testDeferredConflictIsAmberEvenWithEngineConflictBadge() {
        var task = task()
        task.prMergeableState = "conflicting"
        task.conflictResolutionDeferred = true
        task.mergeBlockingState = .init(kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                                       statusLine: "Resolution waits", tooltip: "Resolve on merge")
        let merge = status(task, .merge)
        XCTAssertEqual(merge.tone, .pending)
        XCTAssertEqual(merge.symbol, "arrow.triangle.branch")
        XCTAssertTrue(merge.summary.contains("when merge is requested"))
        task.conflictResolutionDeferred = false
        XCTAssertEqual(status(task, .merge).tone, .attention)
        task.conflictResolutionDeferred = true
        task.blockedReason = "merge_conflict"
        XCTAssertEqual(status(task, .merge).tone, .attention, "Failed resolution must outrank a leftover deferred flag")
    }

    func testMergeResolutionQueueReadinessAndUnknownCompletion() {
        var task = task()
        XCTAssertEqual(status(task, .merge).tone, .neutral)
        task.prMergeableState = "mergeable"
        XCTAssertEqual(status(task, .merge).tone, .neutral)
        task.mergeQueueState = "queued"
        XCTAssertEqual(status(task, .merge).summary, "Merge: in queue")
        XCTAssertEqual(status(task, .merge).tone, .progress)
        task.mergeQueueState = "auto_merge_enabled"
        XCTAssertEqual(status(task, .merge).tone, .progress)
        task.mergeBlockingState = .init(kind: MergeBlockingKind.resolvingConflict,
                                       badgeLabel: "Resolving", statusLine: "Resolving", tooltip: "Resolving")
        XCTAssertEqual(status(task, .merge).tone, .progress)
        task.mergeBlockingState?.kind = MergeBlockingKind.queueRejectedConflict
        XCTAssertEqual(status(task, .merge).tone, .attention)
        task.mergeBlockingState = nil
        task.mergeQueueState = nil
        task.status = "done"
        XCTAssertEqual(status(task, .merge).tone, .neutral, "Closing a work item does not prove a PR merged")
    }

    func testWorkerIdentityActivityAndExit() {
        let task = task()
        XCTAssertEqual(status(task, .worker).tone, .neutral)
        for (activity, tone) in [(WorkerActivity.working, WorkCardStatus.Tone.progress),
                                 (.spawning, .progress), (.waitingOnWork, .progress),
                                 (.waitingForInput, .attention), (.errored, .attention),
                                 (.terminated, .neutral)] {
            let live = WorkerLiveState(name: "Spock", slotId: 1, runId: "worker", model: "gpt-6",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: activity,
                liveStatus: "Running tests", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)
            let worker = status(task, .worker, context: .init(column: .doing, liveState: live))
            XCTAssertEqual(worker.tone, tone)
            if activity != .terminated {
                XCTAssertTrue(worker.summary.contains("Spock · gpt-6"))
                XCTAssertTrue(worker.summary.contains("Running tests"))
            }
        }
    }

    func testRunningExecutionRemainsVisibleBeforeLiveIdentityArrives() {
        let task = task()
        let runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: "running", runStatus: "completed",
            executionID: "worker", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
        let worker = status(task, .worker, context: .init(column: .doing, runtime: runtime))
        XCTAssertEqual(worker.tone, .progress)
        XCTAssertTrue(worker.summary.contains("identity not yet reported"))
    }

    func testRevisionAlwaysPresentAndBlockedRevisionNeedsAttention() {
        var task = task()
        XCTAssertEqual(status(task, .revision).tone, .neutral)
        task.hasInProgressRevision = true
        XCTAssertEqual(status(task, .revision).tone, .progress)
        task.inRevisionBlockedOnly = true
        XCTAssertEqual(status(task, .revision).tone, .attention)
    }

    func testPRSignalsRemainVisibleInDoingAndOnParentPRRevisions() {
        var task = task(kind: "revision")
        task.prURL = nil
        task.revisionParentPrUrl = "https://github.com/example/repo/pull/42"
        task.aiReviewState = "reviewed_all_clear"
        task.ciRequiredState = "success"
        let context = WorkCardSnapshotContext(column: .doing)
        XCTAssertEqual(status(task, .aiReview, context: context).tone, .good)
        XCTAssertEqual(status(task, .ci, context: context).tone, .good)
        task.aiReviewBadge = .init(label: "Review", systemImage: "brain", tooltip: "Review",
                                  findingsMarkdown: "Retained findings")
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        XCTAssertEqual(snapshot.aiReviewBadge?.findingsMarkdown, "Retained findings")
    }
}
