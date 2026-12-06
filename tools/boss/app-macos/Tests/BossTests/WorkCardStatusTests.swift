import AppKit
import XCTest
import SwiftUI
import os
@testable import Boss

@MainActor
final class WorkCardStatusTests: XCTestCase {
    func testStatusPalette() {
        XCTAssertEqual(WorkCardStatus.Tone.good.color, .green)
        XCTAssertEqual(WorkCardStatus.Tone.progress.color, .blue)
        XCTAssertEqual(WorkCardStatus.Tone.attention.color, .red)
        XCTAssertEqual(WorkCardStatus.Tone.neutral.color, .secondary)
    }

    private func task(id: String = "status-card", kind: String = "chore") -> WorkTask {
        WorkTask(id: id, productID: "fixture", projectID: nil, kind: kind,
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
            ("success", .good), ("fail", .pending), ("in_progress", .progress)
        ]
        for (raw, tone) in cases {
            task.ciRequiredState = raw
            XCTAssertEqual(status(task, .ci).tone, tone, raw ?? "nil")
        }
        task.ciRequiredDetail = #"[{"name":"Swift","conclusion":"FAILURE"},{"name":"Rust"}]"#
        XCTAssertEqual(status(task, .ci).detail, "Swift: FAILURE\nRust")
        XCTAssertEqual(status(task, .ci).link?.absoluteString, "https://github.com/example/repo/pull/42/checks")
        task.ciRequiredDetail = "invalid JSON"
        XCTAssertEqual(status(task, .ci).detail, "")
        task.ciRequiredState = "fail"
        let repairing = WorkCardSnapshotContext(column: .review,
            ciFailureBadge: CiFailureBadge(state: .inFlight, attemptsUsed: 1, budget: 3))
        XCTAssertEqual(status(task, .ci, context: repairing).tone, .pending) 
        let stopped = WorkCardSnapshotContext(column: .review, ciRepairStatus: "failed")
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .attention)
        task.blockedReason = "ci_failure_exhausted"
        XCTAssertEqual(status(task, .ci, context: repairing).tone, .attention)

    }

    func testCurrentQueueFailureWithHumanRevisionOverridesStoppedRepair() {
        var task = task()
        task.ciRequiredState = "success"
        let stopped = WorkCardSnapshotContext(column: .review, ciRepairStatus: "abandoned")
        // The engine omits superseded queue failures; green wins over repair history.
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .good)
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "CI failed", tooltip: "Current head failed in queue")
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .attention)
        task.hasInProgressRevision = true
        task.hasInProgressCiFixRevision = true
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .pending)
        XCTAssertTrue(status(task, .ci, context: stopped).summary.contains("repair in progress"))
        XCTAssertFalse(status(task, .ci, context: stopped).summary.contains("stopped"))
        // Blocked CI-fix revision clears hasInProgressCiFixRevision on the engine side.
        task.inRevisionBlockedOnly = true
        task.hasInProgressCiFixRevision = false
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .attention)
    }

    func testUnrelatedRevisionDoesNotMaskQueueFailureOrStoppedRepair() {
        // Active or queued unrelated revisions — including unrelated human-filed
        // revisions (label change, review feedback) and revisions targeting a
        // mismatched head/attempt — set hasInProgressRevision without setting
        // hasInProgressCiFixRevision.
        for label in ["active unrelated human", "queued unrelated human", "mismatched head/attempt"] {
            var queueTask = task()
            queueTask.ciRequiredState = "success"
            queueTask.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
                badgeLabel: "CI", statusLine: "CI failed", tooltip: "Current head failed in queue")
            queueTask.hasInProgressRevision = true
            queueTask.inRevisionBlockedOnly = false
            queueTask.hasInProgressCiFixRevision = false
            let queueResult = status(queueTask, .ci)
            XCTAssertEqual(queueResult.tone, .attention, label)
            XCTAssertTrue(queueResult.summary.contains("needs attention"), label)

            // Ended or abandoned automatic repair stays red when no matching CI-fix revision runs.
            for repairStatus in ["failed", "abandoned"] {
                var endedTask = task()
                endedTask.ciRequiredState = "fail"
                endedTask.hasInProgressRevision = true
                endedTask.inRevisionBlockedOnly = false
                endedTask.hasInProgressCiFixRevision = false
                let stopped = WorkCardSnapshotContext(column: .review, ciRepairStatus: repairStatus)
                let endedResult = status(endedTask, .ci, context: stopped)
                XCTAssertEqual(endedResult.tone, .attention, "\(label) / \(repairStatus)")
                XCTAssertTrue(endedResult.summary.contains("stopped"), "\(label) / \(repairStatus)")
            }
        }

        // A matching human or engine CI-fix revision turns both cases amber ("repair in progress").
        var matchingQueue = task()
        matchingQueue.ciRequiredState = "success"
        matchingQueue.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "CI failed", tooltip: "Current head failed in queue")
        matchingQueue.hasInProgressRevision = true
        matchingQueue.hasInProgressCiFixRevision = true
        let repairingQueue = status(matchingQueue, .ci)
        XCTAssertEqual(repairingQueue.tone, .pending)
        XCTAssertTrue(repairingQueue.summary.contains("repair in progress"))

        var matchingEnded = task()
        matchingEnded.ciRequiredState = "fail"
        matchingEnded.hasInProgressRevision = true
        matchingEnded.hasInProgressCiFixRevision = true
        let repairingEnded = status(matchingEnded, .ci, context: .init(column: .review, ciRepairStatus: "failed"))
        XCTAssertEqual(repairingEnded.tone, .pending)
        XCTAssertTrue(repairingEnded.summary.contains("repair in progress"))

        // Without repair evidence or queue failure, diagnosis-pending stays amber.
        var diagnosisPending = task()
        diagnosisPending.ciRequiredState = "fail"
        diagnosisPending.hasInProgressRevision = true
        diagnosisPending.hasInProgressCiFixRevision = false
        let pendingResult = status(diagnosisPending, .ci)
        XCTAssertEqual(pendingResult.tone, .pending)
        XCTAssertTrue(pendingResult.summary.contains("awaiting diagnosis"))
    }

    func testExhaustedRepairStaysRedWithRunningRevision() {
        var task = task()
        task.ciRequiredState = "fail"
        task.hasInProgressRevision = true
        task.hasInProgressCiFixRevision = true
        task.blockedReason = "ci_failure_exhausted"
        let result = status(task, .ci)
        XCTAssertEqual(result.tone, .attention)
        XCTAssertTrue(result.summary.contains("exhausted"))
        task.blockedReason = nil
        task.reviewBlockedCategory = "ci_fix_exhausted"
        XCTAssertEqual(status(task, .ci).tone, .attention)
    }

    func testWireParserReadsHasInProgressCiFixRevision() {
        let client = EngineClient(socketPath: "/tmp/work-card-status-test.sock")
        var payload: [String: Any] = [
            "id": "task_ci_fix_wire",
            "product_id": "prod_1",
            "kind": "chore",
            "name": "Card",
            "description": "",
            "status": "in_review",
            "priority": "medium",
            "created_at": "2026-12-03",
            "updated_at": "2026-12-03",
        ]
        XCTAssertEqual(client.parseTask(payload)?.hasInProgressCiFixRevision, false)
        payload["has_in_progress_ci_fix_revision"] = true
        XCTAssertEqual(client.parseTask(payload)?.hasInProgressCiFixRevision, true)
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
        XCTAssertEqual(status(task, .ci).tone, .attention)
        XCTAssertEqual(status(task, .ci).builds.first?.url.absoluteString, "https://buildkite.com/example/builds/1")
        task.mergeBlockingState?.kind = MergeBlockingKind.queueRejected
        XCTAssertEqual(status(task, .merge).tone, .attention)
        XCTAssertEqual(status(task, .merge).symbol, "nosign")
        task.mergeIntent = WorkMergeIntent(status: "active")
        XCTAssertEqual(status(task, .merge).tone, .progress)
    }

    func testBlockedMergePopoverPresentsReasonOnceAndRetainsMetadata() {
        let reason = "Review before merging: The approved and repaired patches are too large to compare automatically (198055 bytes)."
        for state in ["needs_review", "lapsed", "invalidated"] {
            var task = task()
            task.mergeIntent = .init(status: state, approvedHeadSha: "97039ca1234",
                                     decidedHeadSha: "8d2a3561234", detail: reason)
            task.mergeBlockingState = .init(kind: MergeBlockingKind.mergeBlocked,
                badgeLabel: "Merge blocked", statusLine: reason, tooltip: reason)
            task.reviewRequiredState = "unknown"
            let context = WorkCardSnapshotContext(column: .review, showsConflictClearedBadge: true)
            let merge = status(task, .merge, context: context)
            XCTAssertEqual(merge.popoverTitle, "Merge blocked: review needed")
            XCTAssertEqual(merge.findingSummary, "The approved and repaired patches are too large to compare automatically (198055 bytes).")
            XCTAssertEqual(merge.findingDetails, [])
            XCTAssertEqual(merge.detail, "97039ca → 8d2a356\nConflict cleared automatically.\nReview state unknown")
            XCTAssertEqual(task.mergeIntent?.popoverText, reason + "\n97039ca → 8d2a356")
            task.mergeIntent?.automaticMerges = 2
            XCTAssertTrue(status(task, .merge).detail.contains("Re-merged automatically 2×"))
        }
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
        XCTAssertEqual(status(task, .ci).tone, .pending)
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

    func testUnrequestedMergeUsesOnlyReportedMergeability() {
        var task = task()
        for raw in [nil, "unknown", "computing", "future_state", "clean", "blocked"] as [String?] {
            task.prMergeableState = raw
            let merge = status(task, .merge)
            XCTAssertEqual(merge.tone, .neutral, raw ?? "nil")
            XCTAssertEqual(merge.summary, "Merge: mergeability unknown")
            XCTAssertTrue(merge.detail.contains("Merge has not been requested yet."))
        }
        task.prMergeableState = "mergeable"
        let merge = status(task, .merge)
        XCTAssertEqual(merge.tone, .good)
        XCTAssertEqual(merge.symbol, "arrow.triangle.branch")
        XCTAssertEqual(merge.summary, "Merge: no conflicts")
        XCTAssertTrue(merge.detail.contains("Merge has not been requested yet."))
        XCTAssertEqual(merge.link?.absoluteString, task.prURL)
        task.prURL = nil
        XCTAssertEqual(status(task, .merge).tone, .neutral)
        XCTAssertEqual(status(task, .merge).summary, "Merge: no pull request")
    }

    func testReportedMergeabilityDoesNotChangeExistingMergeRequests() {
        var task = task()
        task.prMergeableState = "mergeable"
        for state in ["active", "needs_review", "lapsed", "invalidated"] {
            task.mergeIntent = .init(status: state)
            let merge = status(task, .merge)
            XCTAssertEqual(merge.tone, state == "active" ? .progress : .neutral)
            XCTAssertEqual(merge.summary, state == "active" ? "Merge: requested, waiting for readiness" : "Merge: not requested")
        }
        task.mergeIntent = nil
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "CI failed", tooltip: "Build failed")
        XCTAssertEqual(status(task, .merge).tone, .neutral)
        XCTAssertEqual(status(task, .merge).summary, "Merge: not requested")
        task.mergeBlockingState = nil
        task.mergeQueueDetail = #"{"state":"merged"}"#
        XCTAssertEqual(status(task, .merge).summary, "Merge: merged")
        XCTAssertEqual(status(task, .merge).tone, .good)
    }

    func testMergeResolutionQueueReadinessAndUnknownCompletion() {
        var task = task()
        XCTAssertEqual(status(task, .merge).tone, .neutral)
        task.prMergeableState = "mergeable"
        XCTAssertEqual(status(task, .merge).tone, .good)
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
        XCTAssertEqual(status(task, .merge).summary, "Merge: no conflicts", "Closing a work item does not prove a PR merged")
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
                XCTAssertEqual(worker.summary, "Worker: Spock")
                XCTAssertEqual(worker.popoverTitle ?? worker.summary, "Worker: Spock")
                XCTAssertTrue(worker.iconLabel.contains(AgentActivityState(runtime: nil, liveState: live).tooltip))
                XCTAssertTrue(worker.iconLabel.contains("Running tests"))
                XCTAssertEqual(worker.workerRunID, "worker")
                XCTAssertTrue(worker.detail.contains("gpt-6"))
                XCTAssertTrue(worker.detail.contains("Running tests"))
                XCTAssertEqual(worker.workerPersona, "Spock")
            } else {
                XCTAssertNil(worker.workerPersona)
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
        XCTAssertEqual(status(task, .revision).tone, .pending)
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
    func testCIDiagnosisWithoutLegacyBadge() {
        var task = task()
        task.ciRequiredState = "fail"
        for category in ["ci_transient_retrying", "ci_fix_revision_live"] {
            task.reviewBlockedCategory = category
            XCTAssertEqual(status(task, .ci).tone, .pending)
            XCTAssertTrue(status(task, .ci).summary.contains("in progress"))
        }
        for category in ["ci_transient_exhausted", "ci_fix_exhausted"] {
            task.reviewBlockedCategory = category
            XCTAssertEqual(status(task, .ci).tone, .attention)
        }
    }

    func testReviewDiagnosisAndStatePrecedence() {
        var task = task()
        task.aiReviewState = "not_reviewed"
        for category in ["review_gave_up", "review_unreviewed_after_reap"] {
            task.reviewBlockedCategory = category
            XCTAssertEqual(status(task, .aiReview).tone, .attention)
            XCTAssertTrue(status(task, .aiReview).summary.contains("without a verdict"))
        }
        task.reviewBlockedCategory = "review_readmission_pending"
        XCTAssertEqual(status(task, .aiReview).tone, .progress)
        task.reviewBlockedCategory = "review_gave_up"
        for (state, tone) in [("reviewed_all_clear", WorkCardStatus.Tone.good),
                              ("reviewing", .progress), ("review_queued", .progress), ("stale", .neutral)] {
            task.aiReviewState = state
            XCTAssertEqual(status(task, .aiReview).tone, tone)
        }
    }

    func testRevisionBlockReasons() {
        var task = task()
        task.hasInProgressRevision = true
        task.inRevisionBlockedOnly = true
        for (needsHuman, summary, tone) in [
            (false, "Revision: waiting for dependencies", WorkCardStatus.Tone.pending),
            (true, "Revision: needs attention", WorkCardStatus.Tone.attention),
        ] {
            task.revisionBlockState = WorkItemBlockState(
                summary: summary,
                needsHumanAction: needsHuman,
                details: [],
                prerequisites: []
            )
            XCTAssertEqual(status(task, .revision, context: WorkCardSnapshotContext(column: .review)).tone, tone)
        }
    }

    func testHistoryAndHumanReview() {
        var task = task()
        task.mergeQueueState = "queued"
        task.mergeQueueDetail = #"{"enqueued_at":"2026-12-03T10:00:00Z","state":"QUEUED"}"#
        let context = WorkCardSnapshotContext(column: .doing, showsConflictClearedBadge: true, showsCIAutoFixedBadge: true)
        XCTAssertTrue(status(task, .merge, context: context).detail.contains("Queued at 2026-12-03T10:00:00Z"))
        XCTAssertTrue(status(task, .merge, context: context).detail.contains("Conflict cleared"))
        XCTAssertTrue(status(task, .ci, context: context).detail.contains("automatically fixed"))
        task.reviewRequiredState = "changes_requested"
        XCTAssertEqual(status(task, .merge).tone, .attention)
        task.hasInProgressRevision = true
        XCTAssertEqual(status(task, .merge).tone, .pending)
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi, badgeLabel: "CI", statusLine: "Failed", tooltip: "Build failed")
        XCTAssertTrue(status(task, .merge).detail.contains("Dequeued: Build failed"))
    }

    func testTrunkLabelsAndRetiredEntries() {
        var task = task()
        task.mergeQueueState = "queued"
        task.mergeQueueDetail = #"{"source":"trunk","state":"tests_passed"}"#
        XCTAssertTrue(status(task, .merge).summary.contains("Merging…"))
        task.mergeIntent = .init(status: "active")
        for state in ["failed", "pending_failure", "cancelled"] {
            task.mergeQueueDetail = "{\"source\":\"trunk\",\"state\":\"" + state + "\"}"
            XCTAssertEqual(status(task, .merge).tone, .neutral)
        }
    }

    func testFooterEqualityIncludesActions() {
        let snapshot = WorkCardSnapshot.build(task: task(), context: .init(column: .review))
        let action = WorkBoardCardFooterActions(slice: .init(snapshot: snapshot))
        var changed = action
        changed.isRequestingMerge = true
        let slice = WorkBoardCardFooterSlice(snapshot: snapshot)
        XCTAssertNotEqual(WorkBoardCardFooter(slice: slice, actions: action), WorkBoardCardFooter(slice: slice, actions: changed))
    }

    func testMergePopoverAgreesWithAIReviewForFindingsAndFinishedRevision() {
        let recorded = OSAllocatedUnfairLock(initialState: [MergePopoverDiagnostics.UnknownReviewRecord]())
        MergePopoverDiagnostics.resetForTesting()
        MergePopoverDiagnostics.setObserverForTesting { record in
            recorded.withLock { $0.append(record) }
        }
        defer {
            MergePopoverDiagnostics.setObserverForTesting(nil)
            MergePopoverDiagnostics.resetForTesting()
        }

        let r1 = WorkCardRevisionRollup(
            id: "rev-1", revisionSeq: 1, name: "PR #4215 review: 6 finding(s)",
            revisionParentPrUrl: "https://github.com/spinyfin/mono/pull/4215"
        )
        let context = WorkCardSnapshotContext(column: .review, inReviewRevisions: [r1])

        // 1. Dequeued on conflict with active merge intent, finished R1, and clean approved head (#4215).
        var cleanAfterRevision = task()
        cleanAfterRevision.prURL = "https://github.com/spinyfin/mono/pull/4215"
        cleanAfterRevision.reviewRequiredState = "unknown"
        cleanAfterRevision.prMergeableState = "conflicting"
        cleanAfterRevision.aiReviewState = "reviewed_clean_pending"
        cleanAfterRevision.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal.fill",
            tooltip: "AI review passed for the current PR head."
        )
        cleanAfterRevision.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "a1b2c3d4e5f6")
        cleanAfterRevision.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.queueRejectedConflict, badgeLabel: "Queue rejected: conflict",
            statusLine: "Removed from merge queue: conflict",
            tooltip: "Evicted from merge queue due to a merge conflict"
        )
        let aiCleanAfterR1 = status(cleanAfterRevision, .aiReview, context: context)
        let mergeCleanAfterR1 = status(cleanAfterRevision, .merge, context: context)
        XCTAssertEqual(aiCleanAfterR1.tone, .good)
        XCTAssertEqual(aiCleanAfterR1.summary, "AI review: current head is clean (addressed by R1)")
        XCTAssertTrue(mergeCleanAfterR1.detail.contains(aiCleanAfterR1.summary), mergeCleanAfterR1.detail)
        XCTAssertFalse(mergeCleanAfterR1.detail.contains("Review state unknown"), mergeCleanAfterR1.detail)

        // 2. Findings verdict whose revision R1 has finished before head moves.
        var findingsAddressed = task()
        findingsAddressed.reviewRequiredState = "unknown"
        findingsAddressed.aiReviewState = "reviewed_with_findings"
        findingsAddressed.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 6 findings", systemImage: "exclamationmark.circle.fill",
            tooltip: "AI review found issues on the current PR head."
        )
        let aiFindings = status(findingsAddressed, .aiReview, context: context)
        let mergeFindings = status(findingsAddressed, .merge, context: context)
        XCTAssertEqual(aiFindings.tone, .pending)
        XCTAssertEqual(aiFindings.summary, "AI review: 6 findings, addressed by R1")
        XCTAssertTrue(mergeFindings.detail.contains(aiFindings.summary), mergeFindings.detail)
        XCTAssertFalse(mergeFindings.detail.contains("Review state unknown"), mergeFindings.detail)

        // 3. Findings revision delivered without moving the commit (`Findings addressed` badge).
        var unmoved = task()
        unmoved.reviewRequiredState = "unknown"
        unmoved.aiReviewState = "review_not_required"
        unmoved.aiReviewBadge = AIReviewBadgePresentation(
            label: "Findings addressed", systemImage: "checkmark.circle",
            tooltip: "The findings revision delivered without a new commit."
        )
        let aiUnmoved = status(unmoved, .aiReview, context: context)
        let mergeUnmoved = status(unmoved, .merge, context: context)
        XCTAssertEqual(aiUnmoved.tone, .neutral)
        XCTAssertEqual(aiUnmoved.summary, "AI review: findings addressed by R1")
        XCTAssertTrue(mergeUnmoved.detail.contains(aiUnmoved.summary), mergeUnmoved.detail)
        XCTAssertFalse(mergeUnmoved.detail.contains("Review state unknown"), mergeUnmoved.detail)
        XCTAssertTrue(recorded.withLock { $0.isEmpty })
    }

    func testMergePopoverAgreesWithAIReviewForCleanStaleAndNoReview() throws {
        let recorded = OSAllocatedUnfairLock(initialState: [MergePopoverDiagnostics.UnknownReviewRecord]())
        MergePopoverDiagnostics.resetForTesting()
        MergePopoverDiagnostics.setObserverForTesting { record in
            recorded.withLock { $0.append(record) }
        }
        defer {
            MergePopoverDiagnostics.setObserverForTesting(nil)
            MergePopoverDiagnostics.resetForTesting()
        }

        // Clean review on current head (even when GitHub branch-protection review is `"unknown"`).
        for cleanState in ["reviewed_all_clear", "reviewed_clean_pending"] {
            var clean = task()
            clean.reviewRequiredState = "unknown"
            clean.aiReviewState = cleanState
            let ai = status(clean, .aiReview)
            let merge = status(clean, .merge)
            XCTAssertEqual(ai.tone, .good, cleanState)
            XCTAssertEqual(ai.summary, "AI review: current head is clean")
            XCTAssertTrue(merge.detail.contains(ai.summary), merge.detail)
            XCTAssertFalse(merge.detail.contains("Review state unknown"), merge.detail)
        }

        // Stale review (older head): parsed off the wire from `last_reviewed_sha` and via `"stale"`.
        let client = EngineClient(socketPath: "/tmp/boss-merge-popover-test.sock")
        let parsedStale = try XCTUnwrap(client.parseTask([
            "id": "stale-card",
            "product_id": "fixture",
            "kind": "task",
            "name": "Stale PR",
            "description": "",
            "status": "in_review",
            "priority": "medium",
            "pr_url": "https://github.com/example/repo/pull/99",
            "created_at": "2026-12-03",
            "updated_at": "2026-12-03",
            "ai_review_state": "not_reviewed",
            "last_reviewed_sha": "abcdef1234567890",
            "review_required_state": "unknown",
        ]))
        XCTAssertEqual(parsedStale.lastReviewedSha, "abcdef1234567890")
        let aiStale = status(parsedStale, .aiReview)
        let mergeStale = status(parsedStale, .merge)
        XCTAssertEqual(aiStale.tone, .neutral)
        XCTAssertEqual(aiStale.summary, "AI review: stale (older head abcdef1, current head not reviewed)")
        XCTAssertTrue(mergeStale.detail.contains(aiStale.summary), mergeStale.detail)
        XCTAssertFalse(mergeStale.detail.contains("Review state unknown"), mergeStale.detail)

        var explicitStale = task()
        explicitStale.reviewRequiredState = "unknown"
        explicitStale.aiReviewState = "stale"
        let aiExplicitStale = status(explicitStale, .aiReview)
        let mergeExplicitStale = status(explicitStale, .merge)
        XCTAssertEqual(aiExplicitStale.tone, .neutral)
        XCTAssertEqual(aiExplicitStale.summary, "AI review: stale (older head, current head not reviewed)")
        XCTAssertTrue(mergeExplicitStale.detail.contains(aiExplicitStale.summary), mergeExplicitStale.detail)
        XCTAssertFalse(mergeExplicitStale.detail.contains("Review state unknown"), mergeExplicitStale.detail)

        // No review run yet (`not_reviewed` with no `lastReviewedSha`): agrees with AI review icon, not unknown.
        var unreviewed = task()
        unreviewed.reviewRequiredState = "unknown"
        unreviewed.aiReviewState = "not_reviewed"
        let aiUnreviewed = status(unreviewed, .aiReview)
        let mergeUnreviewed = status(unreviewed, .merge)
        XCTAssertEqual(aiUnreviewed.tone, .neutral)
        XCTAssertEqual(aiUnreviewed.summary, "AI review: current head not reviewed")
        XCTAssertTrue(mergeUnreviewed.detail.contains(aiUnreviewed.summary), mergeUnreviewed.detail)
        XCTAssertFalse(mergeUnreviewed.detail.contains("Review state unknown"), mergeUnreviewed.detail)
        XCTAssertTrue(recorded.withLock { $0.isEmpty })

        // No review signal at all for the PR: falls back to `"Review state unknown"` and logs it.
        var noSignal = task(id: "missing-review-signal")
        noSignal.reviewRequiredState = "unknown"
        noSignal.aiReviewState = nil
        let aiNoSignal = status(noSignal, .aiReview)
        let mergeNoSignal = status(noSignal, .merge)
        XCTAssertEqual(aiNoSignal.tone, .neutral)
        XCTAssertEqual(aiNoSignal.summary, "AI review: not started")
        XCTAssertTrue(mergeNoSignal.detail.contains("Review state unknown"), mergeNoSignal.detail)
        let events = recorded.withLock { $0 }
        XCTAssertEqual(events, [
            MergePopoverDiagnostics.UnknownReviewRecord(
                taskID: "missing-review-signal",
                prURL: "https://github.com/example/repo/pull/42",
                status: "in_review",
                aiReviewState: nil,
                reviewRequiredState: "unknown"
            ),
        ])
    }

    private func assertNoBodyLineRepeatsTitle(_ status: WorkCardStatus, file: StaticString = #filePath, line: UInt = #line) {
        let bodyLines = status.detail.isEmpty ? [] : status.detail.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        XCTAssertFalse(bodyLines.contains(""), "Unexpected empty line in detail for \(status.id): \(status.detail.debugDescription)", file: file, line: line)
        let titles = [status.popoverTitle ?? status.summary, status.summary]
        var parts = titles.flatMap { title in
            let titleBody = title.split(separator: ":", maxSplits: 1).dropFirst().first.map {
                String($0).trimmingCharacters(in: .whitespaces)
            } ?? title
            return [title, titleBody]
        }
        for separator in [" — ", " · ", ", "] {
            parts = parts.flatMap { $0.components(separatedBy: separator) }
        }
        let distinctParts = Set(parts.map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty })
        for bodyLine in bodyLines {
            XCTAssertNotEqual(bodyLine, status.summary, "Body line repeated full title for \(status.id)", file: file, line: line)
            for part in distinctParts {
                XCTAssertNotEqual(bodyLine.lowercased(), part.lowercased(),
                                  "Body line '\(bodyLine)' repeated title part '\(part)' for \(status.id)", file: file, line: line)
            }
        }
    }

    func testWorkerCaptureUsesLiveStateComposition() {
        for phase in 0..<3 {
            let worker = BossCardStatusCapture.workerCheckStatus(phase)
            XCTAssertEqual(worker.popoverTitle ?? worker.summary, "Worker: Spock")
            XCTAssertEqual(worker.tone, phase < 2 ? .attention : .progress)
            XCTAssertEqual(worker.workerRunID, "capture-worker")
            XCTAssertEqual(worker.workerCheck, phase == 1 ? .checking : nil)
            XCTAssertTrue(worker.detail.contains(phase < 2
                ? "Hung — driver has stopped responding" : "Agent is actively working"))
            assertNoBodyLineRepeatsTitle(worker)
        }
    }

    func testNoPopoverBodyLineRepeatsTitleOrItsParts() {
        // Worker
        for (activity, hungSince, expectedActivity) in [
            (WorkerActivity.working, nil, "Agent is actively working"),
            (.working, "2026-12-03T12:00:00Z", "Hung — driver has stopped responding"),
            (.waitingForInput, nil, "Waiting on user input"),
        ] {
            let live = WorkerLiveState(name: "Nog", slotId: 1, runId: "worker", model: "gemini-4-neon-medium",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: activity,
                liveStatus: "Running Python analysis on review results", liveStatusAt: nil, recoveryStatus: nil,
                tmuxHosted: true, hungSince: hungSince)
            let worker = status(task(), .worker, context: .init(column: .doing, liveState: live, workerCheck: .checking))
            XCTAssertEqual(worker.popoverTitle ?? worker.summary, "Worker: Nog")
            XCTAssertEqual(worker.detail, "gemini-4-neon-medium\n\(expectedActivity)\nRunning Python analysis on review results")
            XCTAssertEqual(worker.iconLabel, "Worker: Nog — \(expectedActivity) — Running Python analysis on review results")
            XCTAssertEqual(worker.workerRunID, "worker")
            XCTAssertEqual(worker.workerCheck, live.needsAttention ? .checking : nil)
            assertNoBodyLineRepeatsTitle(worker)
        }

        // CI (no checks + auto-fixed, and with structured checks)
        var ciTask = task()
        ciTask.ciRequiredState = "success"
        let ciAutoFixed = status(ciTask, .ci, context: .init(column: .review, showsCIAutoFixedBadge: true))
        XCTAssertEqual(ciAutoFixed.detail, "CI was automatically fixed.")
        assertNoBodyLineRepeatsTitle(ciAutoFixed)
        ciTask.ciRequiredState = "fail"
        ciTask.ciRequiredDetail = #"[{"name":"Swift","conclusion":"FAILURE"},{"name":"Rust","conclusion":"SUCCESS"}]"#
        assertNoBodyLineRepeatsTitle(status(ciTask, .ci))

        // AI Review (clean, findings, blocked reason + badge)
        var reviewTask = task()
        reviewTask.aiReviewState = "reviewed_all_clear"
        XCTAssertEqual(status(reviewTask, .aiReview).detail, "")
        assertNoBodyLineRepeatsTitle(status(reviewTask, .aiReview))
        reviewTask.aiReviewState = "reviewed_with_findings"
        reviewTask.reviewBlockedReason = "Unresolved findings remain."
        reviewTask.aiReviewBadge = .init(label: "AI review: findings", systemImage: "exclamationmark.shield.fill",
                                         tooltip: "Last reviewed abc1234; current head def5678")
        let reviewWithFindings = status(reviewTask, .aiReview)
        XCTAssertEqual(reviewWithFindings.detail, "Unresolved findings remain.\nLast reviewed abc1234; current head def5678\nFinding count is not supplied by the engine.")
        assertNoBodyLineRepeatsTitle(reviewWithFindings)

        for (state, category, expectedSummary) in [
            ("not_reviewed", "review_gave_up", "AI review: failed without a verdict; needs attention"),
            ("stale", "", "AI review: stale (older head abcdef1, current head not reviewed)"),
            ("", "", "AI review: not started"),
        ] {
            var review = task()
            review.aiReviewState = state.isEmpty ? nil : state
            review.reviewBlockedCategory = category.isEmpty ? nil : category
            review.lastReviewedSha = state == "stale" ? "abcdef1234567890" : nil
            review.reviewBlockedReason = "Review service unavailable."
            review.aiReviewBadge = .init(label: "Review", systemImage: "clock", tooltip: "Last attempt at 10:00")
            let reviewStatus = status(review, .aiReview)
            XCTAssertEqual(reviewStatus.summary, expectedSummary)
            XCTAssertEqual(reviewStatus.detail, "Review service unavailable.\nLast attempt at 10:00")
            assertNoBodyLineRepeatsTitle(reviewStatus)
        }

        // Merge
        var queuedGitHub = task()
        queuedGitHub.mergeQueueState = "queued"
        queuedGitHub.mergeQueueDetail = #"{"position":1,"state":"AWAITING_CHECKS","enqueued_at":"2026-12-03T10:00:00Z"}"#
        let ghMerge = status(queuedGitHub, .merge)
        XCTAssertEqual(ghMerge.summary, "Merge: in queue, position 1, awaiting checks")
        assertNoBodyLineRepeatsTitle(ghMerge)

        var queuedTrunk = task()
        queuedTrunk.mergeQueueState = "queued"
        queuedTrunk.mergeQueueDetail = #"{"source":"trunk","state":"tests_passed"}"#
        assertNoBodyLineRepeatsTitle(status(queuedTrunk, .merge))

        var mergedTask = task()
        mergedTask.mergeQueueDetail = #"{"state":"merged","enqueued_at":"2026-12-03T10:00:00Z"}"#
        mergedTask.reviewRequiredState = "approved"
        let merged = status(mergedTask, .merge, context: .init(column: .review, showsConflictClearedBadge: true))
        XCTAssertEqual(merged.summary, "Merge: merged")
        XCTAssertEqual(merged.detail, "Queued at 2026-12-03T10:00:00Z\nConflict cleared automatically.\nApproved")
        XCTAssertFalse(merged.detail.lowercased().contains("merged"))
        assertNoBodyLineRepeatsTitle(merged)

        var endedIntent = task()
        endedIntent.mergeIntent = .init(status: "needs_review", approvedHeadSha: "97039ca1234",
                                        decidedHeadSha: "8d2a3561234", detail: "Review before merging")
        endedIntent.mergeBlockingState = .init(kind: MergeBlockingKind.mergeBlocked, badgeLabel: "Merge blocked",
                                               statusLine: "Review before merging", tooltip: "Review before merging")
        let ended = status(endedIntent, .merge)
        XCTAssertEqual(ended.popoverTitle, "Merge blocked: review needed")
        XCTAssertNil(ended.findingSummary)
        XCTAssertTrue(ended.detail.contains("97039ca → 8d2a356"))
        assertNoBodyLineRepeatsTitle(ended)

        var activeIntent = task()
        activeIntent.mergeIntent = .init(status: "active", approvedHeadSha: "97039ca1234")
        let active = status(activeIntent, .merge)
        XCTAssertEqual(active.summary, "Merge: requested, waiting for readiness")
        assertNoBodyLineRepeatsTitle(active)

        var disarmTask = task()
        disarmTask.mergeQueueDetail = #"{"disarm_error":"Queue service unavailable","status_label":"Retry after reconnecting"}"#
        let disarm = status(disarmTask, .merge)
        XCTAssertEqual(disarm.summary, "Merge: could not pause merging")
        XCTAssertTrue(disarm.detail.contains("Queue service unavailable"))
        XCTAssertTrue(disarm.detail.contains("Retry after reconnecting"))
        assertNoBodyLineRepeatsTitle(disarm)

        var resolvingTask = task()
        resolvingTask.mergeBlockingState = .init(kind: MergeBlockingKind.resolvingConflict, badgeLabel: "Resolving",
                                                statusLine: "Resolving conflicts", tooltip: "A repair worker is updating the branch.")
        let resolving = status(resolvingTask, .merge)
        XCTAssertEqual(resolving.summary, "Merge: resolving conflicts")
        assertNoBodyLineRepeatsTitle(resolving)

        var conflictTask = task()
        conflictTask.prMergeableState = "conflicting"
        conflictTask.mergeBlockingState = .init(kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                                                statusLine: "Conflict", tooltip: "Pull request has conflicts with base.")
        assertNoBodyLineRepeatsTitle(status(conflictTask, .merge))

        var queueRejectedTask = task()
        queueRejectedTask.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejected, badgeLabel: "Rejected",
                                                     statusLine: "Request rejected", tooltip: "Request rejected")
        assertNoBodyLineRepeatsTitle(status(queueRejectedTask, .merge))

        var changesRequestedTask = task()
        changesRequestedTask.reviewRequiredState = "changes_requested"
        assertNoBodyLineRepeatsTitle(status(changesRequestedTask, .merge))
        changesRequestedTask.hasInProgressRevision = true
        let revising = status(changesRequestedTask, .merge)
        XCTAssertEqual(revising.summary, "Merge: requested changes being revised")
        assertNoBodyLineRepeatsTitle(revising)

        assertNoBodyLineRepeatsTitle(status(task(), .merge))

        // Revision
        var revisionTask = task()
        revisionTask.hasInProgressRevision = true
        revisionTask.inRevisionBlockedOnly = true
        revisionTask.revisionBlockState = WorkItemBlockState(
            summary: "Revision: waiting for dependencies",
            needsHumanAction: false,
            details: [],
            prerequisites: []
        )
        let revision = status(revisionTask, .revision, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(revision.summary, "Revision: waiting for dependencies")
        XCTAssertEqual(revision.detail, "")
        assertNoBodyLineRepeatsTitle(revision)
    }

    func testPopoverHeaderAvatarResolvesKnownWorkerAndFallsBackForUnknownAndNonWorker() throws {
        let task = task()
        let nog = WorkerLiveState(
            name: "Nog", slotId: 1, runId: "worker-nog", model: "gemini-4-neon-medium",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .working, liveStatus: "Running Python analysis", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true
        )
        let nogStatus = status(task, .worker, context: .init(column: .doing, liveState: nog))
        XCTAssertEqual(nogStatus.workerPersona, "Nog")
        let resolvedAvatar = try XCTUnwrap(WorkCardStatusDetail.headerAvatar(for: nogStatus))
        let expectedPortrait = try XCTUnwrap(TrekIconAssets.portrait(forPersona: "Nog"))
        XCTAssertTrue(resolvedAvatar === expectedPortrait)

        let unknown = WorkerLiveState(
            name: "UnknownWorker", slotId: 2, runId: "worker-unknown", model: "gemini-4-neon-medium",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .working, liveStatus: "Working", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true
        )
        let unknownStatus = status(task, .worker, context: .init(column: .doing, liveState: unknown))
        XCTAssertEqual(unknownStatus.workerPersona, "UnknownWorker")
        XCTAssertNil(WorkCardStatusDetail.headerAvatar(for: unknownStatus))

        let idleWorkerStatus = status(task, .worker, context: .init(column: .review))
        XCTAssertNil(idleWorkerStatus.workerPersona)
        XCTAssertNil(WorkCardStatusDetail.headerAvatar(for: idleWorkerStatus))

        let nonWorkerWithPersona = WorkCardStatus(
            id: .ci, tone: .good, symbol: "checkmark.circle", summary: "CI: passed",
            workerPersona: "Nog"
        )
        XCTAssertNil(WorkCardStatusDetail.headerAvatar(for: nonWorkerWithPersona))
    }

    func testWorkerPopoverContentRendersKnownAvatarAndFallsBackToGlyphForUnknown() throws {
        func renderPopover(_ status: WorkCardStatus) throws -> Data {
            let host = NSHostingView(
                rootView: WorkCardStatusPopoverContent(status: status)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            host.layoutSubtreeIfNeeded()
            let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: rep)
            XCTAssertGreaterThan(rep.pixelsWide, 100)
            XCTAssertGreaterThan(rep.pixelsHigh, 20)
            return try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        }

        let task = task()
        let nog = WorkerLiveState(
            name: "Nog", slotId: 1, runId: "worker-nog", model: "gemini-4-neon-medium",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .working, liveStatus: "Running Python analysis", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true
        )
        let nogStatus = status(task, .worker, context: .init(column: .doing, liveState: nog))
        var nogWithoutPersona = nogStatus
        nogWithoutPersona.workerPersona = nil
        XCTAssertNotEqual(
            try renderPopover(nogStatus),
            try renderPopover(nogWithoutPersona),
            "Known worker popover must visibly render the portrait instead of the generic symbol"
        )

        let unknown = WorkerLiveState(
            name: "UnknownWorker", slotId: 2, runId: "worker-unknown", model: "gemini-4-neon-medium",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .working, liveStatus: "Working", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true
        )
        let unknownStatus = status(task, .worker, context: .init(column: .doing, liveState: unknown))
        var unknownWithoutPersona = unknownStatus
        unknownWithoutPersona.workerPersona = nil
        XCTAssertEqual(
            try renderPopover(unknownStatus),
            try renderPopover(unknownWithoutPersona),
            "Unknown worker popover must fall back to the generic symbol"
        )
    }

    func testRequestedMergeHeadlineReflectsCurrentGateAfterConflictClears() {
        // Conflict cleared automatically, head advanced, standing merge waits on
        // AI review of the current head while the review pool is full.
        var task = task(id: "pr-4261")
        task.prURL = "https://github.com/spinyfin/mono/pull/4261"
        task.prMergeableState = "mergeable"
        task.ciRequiredState = "success"
        task.aiReviewState = "not_reviewed"
        task.lastReviewedSha = "fe5836f123456"
        task.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "d05ef9b123456")
        let reservationRuntime = WorkTaskRuntime(
            workItemID: task.id, executionStatus: nil, runStatus: nil, executionID: nil,
            dispatchRetryAt: nil, dispatchWaitReason: "review_reservation", dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for a review reservation"
        )
        let context = WorkCardSnapshotContext(
            column: .review, runtime: reservationRuntime, showsConflictClearedBadge: true
        )
        let merge = status(task, .merge, context: context)
        XCTAssertEqual(merge.tone, .progress)
        XCTAssertEqual(merge.summary, "Merge: waiting for AI review of the current head")
        XCTAssertEqual(
            merge.iconLabel,
            "Merge: waiting for AI review of the current head — waiting for a review reservation"
        )
        XCTAssertEqual(
            merge.detail,
            [
                "Review not started: waiting for a review reservation",
                "Requested for d05ef9b, still standing",
                "Conflict cleared automatically.",
                "AI review: waiting for a review reservation",
            ].joined(separator: "\n")
        )
        XCTAssertFalse(merge.summary.lowercased().contains("resolving conflicts"))
        XCTAssertFalse(merge.detail.lowercased().contains("resolving conflicts"))
        assertNoBodyLineRepeatsTitle(merge)

        // Once the review batch is running, do not claim the review has not started.
        let runningRuntime = WorkTaskRuntime(
            workItemID: task.id, executionStatus: "running", runStatus: "running", executionID: "exec_rev",
            dispatchRetryAt: nil, dispatchWaitReason: "review_batch", dispatchWaitSince: nil,
            dispatchWaitLabel: "a review batch is in progress"
        )
        task.aiReviewState = "reviewing"
        let reviewingMerge = status(task, .merge, context: .init(column: .review, runtime: runningRuntime))
        XCTAssertEqual(reviewingMerge.summary, "Merge: waiting for AI review of the current head")
        XCTAssertFalse(reviewingMerge.detail.contains("Review not started"))
        assertNoBodyLineRepeatsTitle(reviewingMerge)

        // Other readiness gates when AI review is clean.
        task.aiReviewState = "reviewed_clean_pending"
        task.ciRequiredState = "in_progress"
        let checksRunning = status(task, .merge)
        XCTAssertEqual(checksRunning.summary, "Merge: waiting for required checks")
        assertNoBodyLineRepeatsTitle(checksRunning)

        task.ciRequiredState = "fail"
        task.hasInProgressRevision = true
        task.hasInProgressCiFixRevision = true
        let ciRepairing = status(task, .merge)
        XCTAssertEqual(ciRepairing.summary, "Merge: waiting for CI repair")
        assertNoBodyLineRepeatsTitle(ciRepairing)

        task.ciRequiredState = "success"
        task.hasInProgressCiFixRevision = false
        let revising = status(task, .merge)
        XCTAssertEqual(revising.summary, "Merge: waiting for revision")
        assertNoBodyLineRepeatsTitle(revising)

        task.hasInProgressRevision = false
        task.aiReviewState = "reviewed_with_findings"
        let findings = status(task, .merge)
        XCTAssertEqual(findings.summary, "Merge: waiting for review findings")
        assertNoBodyLineRepeatsTitle(findings)
    }

    func testLongMergeGateFindingSplitsSummaryStructureAndFooter() {
        let longFinding = """
        Review before merging: The repaired patch diverges from the approved `src/feature.rs` behavior in two places. (1) `operator_question_flags_require_a_complete_question_and_typed_answer` now rejects empty `--explanation-file` paths instead of reading stdin. (2) `progression_verbs_pin_their_wire_shapes` drops the fallback branch when `merge_blocking_state` is absent. Missing tests: `test_empty_explanation_file`, `test_missing_blocking_state`. (tools/boss/engine/core/src/merge_intent.rs, tools/boss/engine/work-db/src/merge_blocking.rs)
        """
        var blockedTask = task()
        blockedTask.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "97039ca1234",
            decidedHeadSha: "8d2a3561234",
            detail: longFinding
        )
        blockedTask.mergeBlockingState = .init(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: longFinding,
            tooltip: longFinding
        )
        blockedTask.aiReviewState = "not_reviewed"
        let context = WorkCardSnapshotContext(column: .review, showsConflictClearedBadge: true)
        let merge = status(blockedTask, .merge, context: context)

        XCTAssertEqual(merge.popoverTitle, "Merge blocked: review needed")
        XCTAssertEqual(
            merge.findingSummary,
            "The repaired patch diverges from the approved `src/feature.rs` behavior in two places."
        )
        XCTAssertEqual(merge.findingDetails, [
            "(1) `operator_question_flags_require_a_complete_question_and_typed_answer` now rejects empty `--explanation-file` paths instead of reading stdin.",
            "(2) `progression_verbs_pin_their_wire_shapes` drops the fallback branch when `merge_blocking_state` is absent.",
            "Missing tests: `test_empty_explanation_file`, `test_missing_blocking_state`.",
            "Files: tools/boss/engine/core/src/merge_intent.rs, tools/boss/engine/work-db/src/merge_blocking.rs",
        ])
        XCTAssertEqual(
            merge.detail,
            "97039ca → 8d2a356\nConflict cleared automatically.\nAI review: current head not reviewed"
        )
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testBacktickSpansRenderMonospaceWithoutHyphenation() {
        let input = "Check `operator_question_flags_require_a_complete_question_and_typed_answer` in `tools/boss/engine/core.rs`."
        let attributed = MergeGateFindingPresentation.attributedString(for: input, textStyle: .caption)
        let rendered = String(attributed.characters)
        XCTAssertFalse(rendered.contains("`"))
        XCTAssertTrue(rendered.contains("operator_\u{200B}question_\u{200B}flags"))
        XCTAssertTrue(rendered.contains("tools/\u{200B}boss/\u{200B}engine/\u{200B}core.rs"))

        let runs = Array(attributed.runs)
        let codeRun = runs.first { String(attributed[$0.range].characters).contains("operator_") }
        XCTAssertEqual(codeRun?.font, .system(.caption, design: .monospaced))
    }

    func testDependencyBlockedRevisionNamesPrTitleStateAndClickableLink() {
        var card = task()
        card.prURL = "https://github.com/brianduff/isse/pull/260"
        card.hasInProgressRevision = true
        card.inRevisionBlockedOnly = true
        card.inProgressRevisionStatus = StatusReasonSummary(
            tone: "pending",
            summary: "Waiting for isse#259 to merge (dependency)",
            detail: "Add parser support — isse#259 (in review)",
            blockers: [
                WaitBlockerRef(
                    workItemID: "task_dep_259",
                    productID: "fixture",
                    shortID: 259,
                    title: "Add parser support",
                    status: "in_review",
                    prURL: "https://github.com/brianduff/isse/pull/259",
                    prLabel: "isse#259",
                    stateLabel: "in review"
                ),
            ]
        )
        // Notice: `inReviewRevisions` is intentionally empty (a dependency-blocked
        // revision is not folded onto the parent card); engine state alone drives it.
        let rev = status(card, .revision, context: .init(column: .review))
        XCTAssertEqual(rev.tone, .pending)
        XCTAssertEqual(rev.summary, "Revision: Waiting for isse#259 to merge (dependency)")
        XCTAssertFalse(rev.summary.contains("reason not reported as requiring human action"))
        XCTAssertEqual(rev.detail, "Add parser support — isse#259 (in review)")
        XCTAssertEqual(rev.blockerLinks.count, 1)
        XCTAssertEqual(rev.blockerLinks[0].name, "Open isse#259 (in review)")
        XCTAssertEqual(rev.blockerLinks[0].url.absoluteString, "https://github.com/brianduff/isse/pull/259")
        assertNoBodyLineRepeatsTitle(rev)
    }

    func testRevisionStatusSummaryKeepsPrerequisiteActions() {
        var card = task()
        card.hasInProgressRevision = true
        card.inRevisionBlockedOnly = true
        card.inProgressRevisionStatus = StatusReasonSummary(
            tone: "pending",
            summary: "Waiting for mono#4255 to merge (dependency)",
            detail: "Fix lint — mono#4255 (in review)\nExtra operator context",
            blockers: [
                WaitBlockerRef(
                    workItemID: "task_lint",
                    productID: "fixture",
                    shortID: 4255,
                    title: "Fix lint",
                    status: "in_review",
                    prURL: "https://github.com/spinyfin/mono/pull/4255",
                    prLabel: "mono#4255",
                    stateLabel: "in review"
                ),
            ]
        )
        let prerequisite = WorkBlockedPrerequisite(
            workItemID: "task_lint",
            productID: "fixture",
            prURL: "https://github.com/spinyfin/mono/pull/4255",
            summary: "Waiting for mono#4255 to merge: Fix lint",
            humanActionLabel: "needs your merge",
            needsHumanAction: true
        )
        card.revisionBlockState = WorkItemBlockState(
            summary: "Revision: needs attention",
            needsHumanAction: true,
            details: [],
            prerequisites: [prerequisite]
        )
        let revision = status(card, .revision, context: .init(column: .review))
        XCTAssertEqual(revision.tone, .attention)
        XCTAssertEqual(revision.summary, "Revision: Waiting for mono#4255 to merge (dependency)")
        XCTAssertEqual(revision.detail, "Extra operator context")
        XCTAssertTrue(revision.blockerLinks.isEmpty)
        XCTAssertEqual(revision.prerequisites.count, 1)
        XCTAssertEqual(revision.prerequisites.first?.workItemID, "task_lint")
        XCTAssertEqual(revision.prerequisites.first?.humanActionLabel, "needs your merge")
        XCTAssertEqual(revision.prerequisites.first?.prURL, prerequisite.prURL)
    }

    func testReviewReservationWaitPropagatesToCardAIReviewAndMergePopovers() {
        var card = task()
        card.aiReviewState = "not_reviewed"
        card.reviewRequiredState = "unknown"
        let runtime = WorkTaskRuntime(
            workItemID: card.id,
            executionStatus: "waiting_review",
            runStatus: nil,
            executionID: "exec_1",
            dispatchRetryAt: nil,
            dispatchWaitReason: "review_reservation",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for a review reservation (review pool full)"
        )
        let liveLine = WorkCardLiveStatus.resolve(task: card, column: .review, runtime: runtime, liveState: nil)
        XCTAssertEqual(liveLine, "Waiting — waiting for a review reservation (review pool full)")

        let context = WorkCardSnapshotContext(column: .review, runtime: runtime, liveStatus: liveLine)
        let ai = status(card, .aiReview, context: context)
        XCTAssertEqual(ai.tone, .progress)
        XCTAssertEqual(ai.summary, "AI review: waiting for a review reservation (review pool full)")
        assertNoBodyLineRepeatsTitle(ai)

        let merge = status(card, .merge, context: context)
        XCTAssertTrue(merge.detail.contains("AI review: waiting for a review reservation (review pool full)"), merge.detail)
        XCTAssertFalse(merge.detail.contains("Review state unknown"), merge.detail)
    }

    func testReviewReservationWaitWithoutCapacityKeepsGenericPhrase() {
        var card = task()
        card.aiReviewState = "not_reviewed"
        card.reviewRequiredState = "unknown"
        let runtime = WorkTaskRuntime(
            workItemID: card.id,
            executionStatus: "waiting_review",
            runStatus: nil,
            executionID: "exec_eligible",
            dispatchRetryAt: nil,
            dispatchWaitReason: "review_reservation",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for a review reservation"
        )
        let liveLine = WorkCardLiveStatus.resolve(task: card, column: .review, runtime: runtime, liveState: nil)
        XCTAssertEqual(liveLine, "Waiting — waiting for a review reservation")
        XCTAssertFalse(liveLine?.contains("review pool full") ?? true)

        let context = WorkCardSnapshotContext(column: .review, runtime: runtime, liveStatus: liveLine)
        let ai = status(card, .aiReview, context: context)
        XCTAssertEqual(ai.summary, "AI review: waiting for a review reservation")
        XCTAssertFalse(ai.summary.contains("review pool full"))
    }

    func testWaitingMetadataBlockerTitleLineIncludesTitleAndState() {
        let blocker = DispatchWaitBlocker(
            workItemID: "task_dep",
            productID: "fixture",
            shortID: 259,
            title: "Add parser support",
            prURL: "https://github.com/brianduff/isse/pull/259",
            prLabel: "isse#259",
            stateLabel: "in review"
        )
        XCTAssertEqual(
            WorkCardWaitingMetadata.blockerTitleLine(blocker),
            "Add parser support (in review)"
        )
        let untitled = DispatchWaitBlocker(
            workItemID: "task_dep",
            productID: "fixture",
            shortID: 259
        )
        XCTAssertNil(WorkCardWaitingMetadata.blockerTitleLine(untitled))
    }

    func testRevisionQueuedSummaryDoesNotSayReasonUnknown() {
        var card = task()
        card.hasInProgressRevision = true
        card.inRevisionBlockedOnly = false
        let rev = status(card, .revision)
        XCTAssertEqual(rev.summary, "Revision: queued or running")
        XCTAssertFalse(rev.summary.contains("reason unknown"))
    }

    func testUnknownRevisionBlockReasonSaysReasonUnknownAndLogsDiagnostics() {
        let recorded = OSAllocatedUnfairLock(initialState: [RevisionPopoverDiagnostics.UnknownRevisionBlockRecord]())
        RevisionPopoverDiagnostics.resetForTesting()
        RevisionPopoverDiagnostics.setObserverForTesting { record in
            recorded.withLock { $0.append(record) }
        }
        defer {
            RevisionPopoverDiagnostics.setObserverForTesting(nil)
            RevisionPopoverDiagnostics.resetForTesting()
        }

        // Case 1: engine explicitly flagged `reasonUnknown = true`.
        var withEngine = task(id: "unk-engine")
        withEngine.hasInProgressRevision = true
        withEngine.inRevisionBlockedOnly = true
        withEngine.inProgressRevisionStatus = StatusReasonSummary(
            tone: "pending",
            summary: "blocked — reason unknown",
            reasonUnknown: true
        )
        let revEngine = status(withEngine, .revision)
        XCTAssertEqual(revEngine.tone, .pending)
        XCTAssertEqual(revEngine.summary, "Revision: blocked — reason unknown")
        XCTAssertFalse(revEngine.summary.contains("reason not reported as requiring human action"))

        // Case 2: legacy / missing engine summary with no folded revision reason.
        var withoutEngine = task(id: "unk-fallback")
        withoutEngine.hasInProgressRevision = true
        withoutEngine.inRevisionBlockedOnly = true
        let revFallback = status(withoutEngine, .revision)
        XCTAssertEqual(revFallback.tone, .pending)
        XCTAssertEqual(revFallback.summary, "Revision: blocked — reason unknown")
        XCTAssertFalse(revFallback.summary.contains("reason not reported as requiring human action"))

        let events = recorded.withLock { $0 }
        XCTAssertEqual(events.count, 2)
        XCTAssertEqual(events[0].taskID, "unk-engine")
        XCTAssertTrue(events[0].hasEngineSummary)
        XCTAssertEqual(events[1].taskID, "unk-fallback")
        XCTAssertFalse(events[1].hasEngineSummary)
    }

    func testWireParserReadsRevisionStatusBlockedSummaryAndEnrichedBlocker() throws {
        let client = EngineClient(socketPath: "/tmp/work-card-reason-parse.sock")
        let parsed = try XCTUnwrap(client.parseTask([
            "id": "task_reason_wire",
            "product_id": "prod_1",
            "kind": "chore",
            "name": "Rebase PR",
            "description": "",
            "status": "in_review",
            "priority": "medium",
            "pr_url": "https://github.com/brianduff/isse/pull/260",
            "created_at": "2026-12-04",
            "updated_at": "2026-12-04",
            "has_in_progress_revision": true,
            "in_revision_blocked_only": true,
            "in_progress_revision_status": [
                "tone": "pending",
                "summary": "Waiting for isse#259 to merge (dependency)",
                "detail": "Add parser — isse#259 (in review)",
                "blockers": [[
                    "work_item_id": "task_dep",
                    "product_id": "prod_1",
                    "short_id": 259,
                    "kind": "task",
                    "title": "Add parser",
                    "status": "in_review",
                    "pr_url": "https://github.com/brianduff/isse/pull/259",
                    "pr_label": "isse#259",
                    "state_label": "in review",
                ]],
            ],
            "blocked_status_summary": [
                "tone": "pending",
                "summary": "Blocked: reason unknown",
                "reason_unknown": true,
            ],
        ]))
        XCTAssertEqual(parsed.inProgressRevisionStatus?.summary, "Waiting for isse#259 to merge (dependency)")
        XCTAssertEqual(parsed.inProgressRevisionStatus?.blockers.first?.prLabel, "isse#259")
        XCTAssertEqual(parsed.blockedStatusSummary?.reasonUnknown, true)

        let rt = try XCTUnwrap(client.parseTaskRuntime([
            "work_item_id": "task_reason_wire",
            "dispatch_wait_reason": "waiting_dependency",
            "dispatch_wait_label": "waiting for isse#259",
            "dispatch_wait_blocker": [
                "work_item_id": "task_dep",
                "product_id": "prod_1",
                "short_id": 259,
                "kind": "task",
                "title": "Add parser",
                "pr_url": "https://github.com/brianduff/isse/pull/259",
                "pr_label": "isse#259",
                "state_label": "in review",
            ],
        ]))
        XCTAssertEqual(rt.dispatchWaitBlocker?.prLabel, "isse#259")
        XCTAssertEqual(rt.dispatchWaitBlocker?.stateLabel, "in review")
    }



    func testBlockedRevisionRendersUnmetPrerequisitesWithLinksAndHumanAction() throws {
        let client = EngineClient(socketPath: "/tmp/nonexistent-boss-test.sock")
        let payload: [String: Any] = [
            "id": "task_followup",
            "product_id": "prod_1",
            "kind": "followup",
            "name": "Post-merge findings follow-up",
            "description": "",
            "status": "in_review",
            "pr_url": "https://github.com/spinyfin/mono/pull/4100",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "has_in_progress_revision": true,
            "in_revision_blocked_only": true,
            "revision_block_state": [
                "summary": "Revision: needs attention",
                "needs_human_action": true,
                "details": [],
                "prerequisites": [
                    [
                        "work_item_id": "chore_4255",
                        "product_id": "prod_1",
                        "pr_url": "https://github.com/spinyfin/mono/pull/4255",
                        "summary": "Waiting for PR #4255 to merge: Fix lint",
                        "human_action_label": "needs your merge",
                        "needs_human_action": true,
                    ],
                    [
                        "work_item_id": "rev_2",
                        "product_id": "prod_1",
                        "summary": "Waiting for revision R2 (Address review) to finish",
                        "needs_human_action": false,
                    ],
                ],
            ],
        ]
        let parsed = try XCTUnwrap(client.parseTask(payload))
        let revision = status(parsed, .revision, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(revision.tone, .attention)
        XCTAssertEqual(revision.summary, "Revision: needs attention")
        XCTAssertEqual(revision.prerequisites.count, 2)
        XCTAssertEqual(revision.prerequisites[0].summary, "Waiting for PR #4255 to merge: Fix lint")
        XCTAssertEqual(revision.prerequisites[0].prURL, "https://github.com/spinyfin/mono/pull/4255")
        XCTAssertEqual(revision.prerequisites[0].humanActionLabel, "needs your merge")
        XCTAssertEqual(revision.prerequisites[1].summary, "Waiting for revision R2 (Address review) to finish")
        XCTAssertNil(revision.prerequisites[1].prURL)
        XCTAssertEqual(revision.prerequisites[1].workItemID, "rev_2")

        // Render the popover with and without prerequisites to verify visible output.
        func renderPopover(_ status: WorkCardStatus) throws -> Data {
            let host = NSHostingView(
                rootView: WorkCardStatusPopoverContent(
                    status: status,
                    onRevealRevision: {},
                    onRevealPrerequisite: { _ in }
                )
                .background(Color(nsColor: .windowBackgroundColor))
            )
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            host.layoutSubtreeIfNeeded()
            let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: rep)
            return try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        }

        var withoutPrereqs = revision
        withoutPrereqs.prerequisites = []
        XCTAssertNotEqual(
            try renderPopover(revision),
            try renderPopover(withoutPrereqs),
            "Blocked revision popover must visibly render unmet prerequisites and their links"
        )

        // Fallback when no reason or prerequisites are recorded.
        var noReasonTask = task()
        noReasonTask.hasInProgressRevision = true
        noReasonTask.inRevisionBlockedOnly = true
        let fallback = status(noReasonTask, .revision, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(fallback.summary, "Revision: blocked — reason unknown")
        XCTAssertEqual(fallback.tone, .pending)
    }

    func testBlockedChoreAndProjectTaskRenderEngineBlockStateAndPrerequisites() throws {
        let client = EngineClient(socketPath: "/tmp/nonexistent-boss-test.sock")

        // Blocked chore waiting on an unfinished project and an open PR.
        let chorePayload: [String: Any] = [
            "id": "task_chore_blocked",
            "product_id": "prod_1",
            "kind": "chore",
            "name": "Cleanup legacy auth",
            "description": "",
            "status": "blocked",
            "blocked_reason": "dependency",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "block_state": [
                "summary": "Blocked: needs attention",
                "needs_human_action": true,
                "details": [],
                "prerequisites": [
                    [
                        "work_item_id": "proj_auth",
                        "product_id": "prod_1",
                        "summary": "Waiting for project Auth migration to finish",
                        "human_action_label": "in progress",
                        "needs_human_action": false,
                    ],
                    [
                        "work_item_id": "task_pr_4255",
                        "product_id": "prod_1",
                        "pr_url": "https://github.com/spinyfin/mono/pull/4255",
                        "summary": "Waiting for PR #4255 to merge: Fix lint",
                        "human_action_label": "needs your merge",
                        "needs_human_action": true,
                    ],
                ],
            ],
        ]
        let blockedChore = try XCTUnwrap(client.parseTask(chorePayload))
        let choreStatus = status(blockedChore, .revision, context: WorkCardSnapshotContext(column: .backlog))
        XCTAssertEqual(choreStatus.tone, .attention)
        XCTAssertEqual(choreStatus.summary, "Blocked: needs attention")
        XCTAssertEqual(choreStatus.symbol, "exclamationmark.octagon.fill")
        XCTAssertEqual(choreStatus.prerequisites.count, 2)
        XCTAssertEqual(choreStatus.prerequisites[0].workItemID, "proj_auth")
        XCTAssertEqual(choreStatus.prerequisites[0].summary, "Waiting for project Auth migration to finish")
        XCTAssertEqual(choreStatus.prerequisites[1].prURL, "https://github.com/spinyfin/mono/pull/4255")
        XCTAssertTrue(choreStatus.prerequisites[1].needsHumanAction)

        // Blocked project task waiting on dependencies without human action.
        var projectTask = task(id: "task_proj_1", kind: "project_task")
        projectTask.status = "blocked"
        projectTask.prURL = nil
        projectTask.blockedReason = "dependency"
        projectTask.blockState = WorkItemBlockState(
            summary: "Blocked: waiting for dependencies",
            needsHumanAction: false,
            details: [],
            prerequisites: [
                WorkBlockedPrerequisite(
                    workItemID: "task_prev",
                    productID: "prod_1",
                    prURL: nil,
                    summary: "Waiting for Step 1 to finish",
                    humanActionLabel: "in progress",
                    needsHumanAction: false
                ),
            ]
        )
        let projTaskStatus = status(projectTask, .revision, context: WorkCardSnapshotContext(column: .backlog))
        XCTAssertEqual(projTaskStatus.tone, .pending)
        XCTAssertEqual(projTaskStatus.summary, "Blocked: waiting for dependencies")
        XCTAssertEqual(projTaskStatus.prerequisites.map(\.summary), ["Waiting for Step 1 to finish"])

        // Prefer engine blockedStatusSummary when present on a blocked card.
        var engineBlockedChore = task(id: "task_chore_engine", kind: "chore")
        engineBlockedChore.status = "blocked"
        engineBlockedChore.prURL = nil
        engineBlockedChore.blockedStatusSummary = StatusReasonSummary(
            tone: "attention",
            summary: "Blocked: awaiting gatekeeper decision"
        )
        let engineBlockedStatus = status(engineBlockedChore, .revision, context: WorkCardSnapshotContext(column: .backlog))
        XCTAssertEqual(engineBlockedStatus.tone, .attention)
        XCTAssertEqual(engineBlockedStatus.summary, "Blocked: awaiting gatekeeper decision")

        // Fallback when a blocked chore has neither blockedStatusSummary nor blockState.
        let recorded = OSAllocatedUnfairLock(initialState: [RevisionPopoverDiagnostics.UnknownRevisionBlockRecord]())
        RevisionPopoverDiagnostics.resetForTesting()
        RevisionPopoverDiagnostics.setObserverForTesting { record in
            recorded.withLock { $0.append(record) }
        }
        defer {
            RevisionPopoverDiagnostics.setObserverForTesting(nil)
            RevisionPopoverDiagnostics.resetForTesting()
        }
        var fallbackChore = task(id: "task_chore_fallback", kind: "chore")
        fallbackChore.status = "blocked"
        fallbackChore.prURL = nil
        fallbackChore.blockedReason = "human"
        let fallbackStatus = status(fallbackChore, .revision, context: WorkCardSnapshotContext(column: .backlog))
        XCTAssertEqual(fallbackStatus.tone, .pending)
        XCTAssertEqual(fallbackStatus.summary, "Blocked: reason unknown")
        XCTAssertEqual(fallbackStatus.detail, "human")
        XCTAssertEqual(recorded.withLock { $0.map(\.taskID) }, ["task_chore_fallback"])
    }

    func testStandaloneBlockedRevisionRendersEngineBlockStateAndFallback() throws {
        var standalone = task(id: "task_rev_3", kind: "revision")
        standalone.status = "blocked"
        standalone.prURL = nil
        standalone.revisionParentPrUrl = "https://github.com/spinyfin/mono/pull/4100"
        standalone.blockedReason = "dependency"
        standalone.blockState = WorkItemBlockState(
            summary: "Revision: waiting for dependencies",
            needsHumanAction: false,
            details: [],
            prerequisites: [
                WorkBlockedPrerequisite(
                    workItemID: "task_rev_2",
                    productID: "prod_1",
                    prURL: nil,
                    summary: "Waiting for revision R2 (Address review) to finish",
                    humanActionLabel: nil,
                    needsHumanAction: false
                ),
            ]
        )
        let pending = status(standalone, .revision, context: WorkCardSnapshotContext(column: .doing))
        XCTAssertEqual(pending.tone, .pending)
        XCTAssertEqual(pending.symbol, "arrow.triangle.2.circlepath")
        XCTAssertEqual(pending.summary, "Revision: waiting for dependencies")
        XCTAssertEqual(pending.prerequisites.map(\.summary), ["Waiting for revision R2 (Address review) to finish"])

        standalone.blockState = WorkItemBlockState(
            summary: "Revision: needs attention",
            needsHumanAction: true,
            details: ["Needs operator answer"],
            prerequisites: []
        )
        let attention = status(standalone, .revision, context: WorkCardSnapshotContext(column: .doing))
        XCTAssertEqual(attention.tone, .attention)
        XCTAssertEqual(attention.summary, "Revision: needs attention")
        XCTAssertEqual(attention.detail, "Needs operator answer")

        // Fallback when engine blockedStatusSummary and blockState are absent.
        standalone.blockState = nil
        standalone.blockedReason = "human"
        let fallback = status(standalone, .revision, context: WorkCardSnapshotContext(column: .doing))
        XCTAssertEqual(fallback.tone, .pending)
        XCTAssertEqual(fallback.summary, "Revision: blocked — reason unknown")
    }
}
