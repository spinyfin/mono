import AppKit
import XCTest
import SwiftUI
import os
@testable import Boss

@MainActor
final class WorkCardStatusTests: XCTestCase {
    func testEngineMergeStatusReplacesIndependentDiagnostics() {
        var card = task()
        card.prMergeableState = "conflicting"
        card.aiReviewState = "stale"
        card.lastReviewedSha = "dec161c"
        card.mergeQueueState = "resolving_conflicts"
        card.ciRequiredState = "fail"
        card.ciRequiredDetail = #"[{"name":"Swift","conclusion":"FAILURE","target_url":"https://buildkite.com/example/builds/1"}]"#
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: resolving conflicts",
            "detail": "Boss is fixing the merge conflict.",
            "tone": "progress"
        ])
        let merge = status(card, .merge, context: .init(column: .review, showsConflictClearedBadge: true))
        XCTAssertEqual(merge.summary, "Merge: resolving conflicts")
        XCTAssertEqual(merge.detail, card.mergePopoverStatus?.detail)
        XCTAssertEqual(merge.tone, .progress)
        XCTAssertNil(merge.shaComparison)
        XCTAssertNil(merge.findingSummary)
        XCTAssertEqual(merge.link?.absoluteString, card.prURL)
        XCTAssertEqual(merge.builds.first?.url.absoluteString, "https://buildkite.com/example/builds/1")
    }

    func testEngineMergeStatusKeepsQueueLinksAndFullDetail() {
        let queueURL = "https://github.com/spinyfin/mono/queue/main"
        let detail = String(repeating: "The repair changed how pending requests are resumed. ", count: 40)
            + "\nReview these changes, then request the merge again."
        for state: String? in ["queued", "auto_merge_enabled", nil] {
            var card = task()
            card.mergeQueueState = state
            card.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "0610e17")
            card.mergePopoverStatus = WorkMergePopoverStatus.parse([
                "summary": "Merge: review needed", "detail": detail, "tone": "attention"
            ])
            card.mergeQueueDetail = "{\"source\":\"github\",\"queue_url\":\"" + queueURL + "\"}"
            let merge = status(card, .merge)
            XCTAssertEqual(merge.detail, detail)
            XCTAssertEqual(merge.secondaryLink?.absoluteString, queueURL)
            XCTAssertEqual(merge.secondaryLinkTitle, "Open merge queue")
            for terminal in ["merged", "failed"] {
                card.mergeQueueDetail = "{\"source\":\"trunk\",\"state\":\"" + terminal
                    + "\",\"queue_url\":\"" + queueURL + "\"}"
                XCTAssertNil(status(card, .merge).secondaryLink)
            }
            card.mergeQueueState = "merged"
            card.mergeQueueDetail = "{\"source\":\"github\",\"queue_url\":\"" + queueURL + "\"}"
            XCTAssertNil(status(card, .merge).secondaryLink)
        }
    }

    func testCompletedCardDoesNotReassembleHistoricalMergeDiagnostics() {
        var card = task()
        card.lastReviewedSha = "dec161c"
        card.aiReviewState = "stale"
        card.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "0610e17")
        for state in ["done", "archived"] {
            card.status = state
            let merge = status(card, .merge, context: .init(column: .done, showsConflictClearedBadge: true))
            XCTAssertEqual(merge.summary, "Merge: see pull request")
            XCTAssertEqual(merge.detail, "Open the pull request to check its final merge status.")
            XCTAssertNil(merge.shaComparison)
        }
    }

    func testStatusPalette() {
        XCTAssertEqual(WorkCardStatus.Tone.good.color, .green)
        XCTAssertEqual(WorkCardStatus.Tone.progress.color, .blue)
        XCTAssertEqual(WorkCardStatus.Tone.attention.color, .red)
        XCTAssertEqual(WorkCardStatus.Tone.neutral.color, .secondary)
    }

    func testEngineMergeStatusNamesWhoActsNextAndOffersTheStep() {
        var card = task()
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: review needed",
            "detail": "The pull request changed beyond what automatic fixes account for.\nReview these changes, then request the merge again.",
            "tone": "attention", "next_actor": "human", "next_step": "Waiting on you.", "action": "request_merge",
        ])
        let merge = status(card, .merge)
        XCTAssertEqual(merge.nextStep, "Waiting on you.")
        XCTAssertTrue(merge.waitsOnPerson)
        XCTAssertEqual(merge.mergeAction, .requestMerge)

        var requested = 0
        let handlers = WorkMergeActionHandlers(requestMerge: { requested += 1 })
        let offered = WorkCardMergeNextStep.offeredButton(status: merge, handlers: handlers)
        XCTAssertEqual(offered?.title, "Request merge")
        offered?.handler()
        XCTAssertEqual(requested, 1)

        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: conflict fix failed",
            "detail": "Automatic conflict fix failed (failed: product_decision_required).\nRequest merge to retry the conflict fix.",
            "tone": "attention", "next_actor": "human", "next_step": "Waiting on you.", "action": "request_merge",
            "retry_conflict_fix": true,
        ])
        XCTAssertEqual(WorkCardMergeNextStep.offeredButton(status: status(card, .merge), handlers: handlers)?.title, "Merge (retries the conflict fix)")
        // A card that cannot serve the step shows no button for it, and still says who acts.
        XCTAssertNil(WorkCardMergeNextStep.offeredButton(status: merge, handlers: WorkMergeActionHandlers()))
        XCTAssertTrue(WorkCardMergeNextStep.hasContent(status: merge, handlers: WorkMergeActionHandlers()))

        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: updating the pull request", "detail": "Boss is working on changes.", "tone": "progress",
            "next_actor": "boss", "next_step": "Waiting on Boss. Nothing is needed from you.",
        ])
        let waiting = status(card, .merge)
        XCTAssertEqual(waiting.nextStep, "Waiting on Boss. Nothing is needed from you.")
        XCTAssertFalse(waiting.waitsOnPerson)
        XCTAssertNil(waiting.mergeAction)
        XCTAssertNil(WorkCardMergeNextStep.offeredButton(status: waiting, handlers: handlers))

        // A status with no pending step adds nothing to the popover.
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: merged", "detail": "The pull request has merged.", "tone": "good",
        ])
        let merged = status(card, .merge)
        XCTAssertNil(merged.nextStep)
        XCTAssertFalse(WorkCardMergeNextStep.hasContent(status: merged, handlers: handlers))
    }

    func testEveryOfferedMergeStepHasAControlAndPrecedingWorkRunsFirst() {
        var order: [String] = []
        func note(_ name: String) -> () -> Void { { order.append(name) } }
        let handlers = WorkMergeActionHandlers(
            startReview: note("start_review"), requestMerge: note("request_merge"), openRevision: note("open_revision"),
            readReviewFindings: note("read_review_findings"), unpark: note("unpark"),
            unparkProject: note("unpark_project"), resumeDispatch: note("resume_dispatch")
        ).preceded(by: note("dismiss"))
        for action in WorkMergePopoverAction.allCases {
            var card = task()
            card.mergePopoverStatus = WorkMergePopoverStatus.parse([
                "summary": "Merge: needs attention", "detail": "Detail.", "tone": "attention",
                "next_actor": "human", "next_step": "Waiting on you.", "action": action.rawValue,
            ])
            let merge = status(card, .merge)
            XCTAssertEqual(merge.mergeAction, action)
            if action == .openPullRequest {
                // The popover's pull request link is the control for this step.
                XCTAssertNil(action.buttonTitle)
                XCTAssertEqual(merge.link?.absoluteString, card.prURL)
                XCTAssertEqual(merge.linkTitle, "Open pull request")
                continue
            }
            order = []
            let offered = WorkCardMergeNextStep.offeredButton(status: merge, handlers: handlers)
            XCTAssertEqual(offered?.title.isEmpty, false, action.rawValue)
            offered?.handler()
            if action == .startReview {
                // Same wrapping as WorkBoardCardStatusButton: Start AI review
                // must not dismiss, or the pending and error states vanish.
                XCTAssertEqual(order, [action.rawValue])
            } else {
                XCTAssertEqual(order, ["dismiss", action.rawValue])
            }
        }

        // A step this build does not know is ignored, and the status still reads.
        var card = task()
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: needs attention", "detail": "Detail.", "tone": "attention",
            "next_actor": "human", "next_step": "Waiting on you.", "action": "a_step_added_later",
        ])
        let unknown = status(card, .merge)
        XCTAssertNil(unknown.mergeAction)
        XCTAssertEqual(unknown.nextStep, "Waiting on you.")
    }

    func testMergeNextStepRendersTheRequestAndItsConfirmation() throws {
        var card = task()
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: review needed", "detail": "Review these changes, then request the merge again.",
            "tone": "attention", "next_actor": "human", "next_step": "Waiting on you.", "action": "request_merge",
        ])
        let merge = status(card, .merge)
        func height(_ content: WorkCardStatusPopoverContent) -> CGFloat {
            let host = NSHostingView(rootView: content)
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            host.layoutSubtreeIfNeeded()
            return host.fittingSize.height
        }
        let handlers = WorkMergeActionHandlers(requestMerge: {})
        let withoutStep = height(WorkCardStatusPopoverContent(status: WorkCardStatus(
            id: .merge, tone: merge.tone, symbol: merge.symbol, summary: merge.summary,
            detail: merge.detail, link: merge.link
        )))
        let offered = height(WorkCardStatusPopoverContent(status: merge, mergeActions: handlers))
        let confirming = height(WorkCardStatusPopoverContent(
            status: merge, mergeActions: handlers, confirmingMergeRequest: true
        ))
        XCTAssertGreaterThan(offered, withoutStep)
        XCTAssertGreaterThan(confirming, offered)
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
        // Passing PR checks stay green on `.ci`; merge-queue ejection belongs to `.merge`.
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .good)
        task.ciRequiredState = "fail"
        task.ciRequiredDetail = #"[{"name":"merge-group","conclusion":"FAILURE","surface":"merge_queue","pr_head_ci_state":"success"}]"#
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "CI failed", tooltip: "Current head failed in queue")
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .good)
        XCTAssertEqual(status(task, .ci, context: stopped).summary, "CI: all required checks passed")
        XCTAssertEqual(status(task, .merge, context: stopped).tone, .attention)
        XCTAssertTrue(status(task, .merge, context: stopped).summary.contains("automatic repair stopped"))
        task.hasInProgressRevision = true
        task.hasInProgressCiFixRevision = true
        XCTAssertEqual(status(task, .ci, context: stopped).tone, .good)
        XCTAssertEqual(status(task, .merge, context: stopped).tone, .pending)
        XCTAssertTrue(status(task, .merge, context: stopped).summary.contains("repair in progress"))
        XCTAssertFalse(status(task, .merge, context: stopped).summary.contains("stopped"))
        // Blocked CI-fix revision clears hasInProgressCiFixRevision on the engine side.
        task.inRevisionBlockedOnly = true
        task.hasInProgressCiFixRevision = false
        XCTAssertEqual(status(task, .merge, context: stopped).tone, .attention)
    }

    func testUnrelatedRevisionDoesNotMaskQueueFailureOrStoppedRepair() {
        // Active or queued unrelated revisions — including unrelated human-filed
        // revisions (label change, review feedback) and revisions targeting a
        // mismatched head/attempt — set hasInProgressRevision without setting
        // hasInProgressCiFixRevision.
        for label in ["active unrelated human", "queued unrelated human", "mismatched head/attempt"] {
            var queueTask = task()
            queueTask.ciRequiredState = "fail"
            queueTask.ciRequiredDetail = #"[{"name":"merge-group","conclusion":"FAILURE","surface":"merge_queue","pr_head_ci_state":"success"}]"#
            queueTask.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
                badgeLabel: "CI", statusLine: "Merge queue rejected due to failing checks",
                tooltip: "Current head failed in queue")
            queueTask.hasInProgressRevision = true
            queueTask.inRevisionBlockedOnly = false
            queueTask.hasInProgressCiFixRevision = false
            XCTAssertEqual(status(queueTask, .ci).tone, .good, label)
            let queueResult = status(queueTask, .merge)
            XCTAssertEqual(queueResult.tone, .attention, label)
            XCTAssertTrue(queueResult.summary.contains("Merge queue rejected due to failing checks"), label)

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
        matchingQueue.ciRequiredState = "fail"
        matchingQueue.ciRequiredDetail = #"[{"name":"merge-group","conclusion":"FAILURE","surface":"merge_queue","pr_head_ci_state":"success"}]"#
        matchingQueue.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "Merge queue rejected due to failing checks",
            tooltip: "Current head failed in queue")
        matchingQueue.hasInProgressRevision = true
        matchingQueue.hasInProgressCiFixRevision = true
        XCTAssertEqual(status(matchingQueue, .ci).tone, .good)
        let repairingQueue = status(matchingQueue, .merge)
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
        XCTAssertEqual(result.grantCiFixWorkItemID, task.id)
        XCTAssertEqual(result.grantCiFixDisabledReason, "A CI-fix revision is already queued or running")
        XCTAssertEqual(result.ciFixRevisionStatus, "CI-fix revision is queued")
        task.blockedReason = nil
        task.reviewBlockedCategory = "ci_fix_exhausted"
        XCTAssertEqual(status(task, .ci).tone, .attention)
    }

    func testExhaustedPopoverOffersTryAgainUntilClosedOrMerged() {
        var task = task()
        task.ciRequiredState = "fail"
        task.blockedReason = "ci_failure_exhausted"
        let enabled = status(task, .ci)
        XCTAssertEqual(enabled.grantCiFixWorkItemID, task.id)
        XCTAssertNil(enabled.grantCiFixDisabledReason)
        XCTAssertNil(enabled.ciFixRevisionStatus)

        task.status = "done"
        let merged = status(task, .ci)
        XCTAssertEqual(merged.grantCiFixDisabledReason, "This pull request has merged")

        task.status = "cancelled"
        let closed = status(task, .ci)
        XCTAssertEqual(closed.grantCiFixDisabledReason, "This pull request is closed")
    }

    func testGrantedAttemptCountAppearsOnCIStatus() {
        var task = task()
        task.ciRequiredState = "fail"
        task.blockedReason = "ci_failure_exhausted"
        let badge = CiFailureBadge(state: .exhausted, attemptsUsed: 4, budget: 3, attemptsGranted: 1)
        let granted = status(task, .ci, context: .init(column: .review, ciFailureBadge: badge))
        XCTAssertTrue(granted.summary.contains("4 (1 granted)"))
        XCTAssertEqual(granted.grantCiFixWorkItemID, task.id)
        XCTAssertEqual(badge.attemptCountLabel, "4 (1 granted)")
        XCTAssertEqual(
            CiFailureBadge(state: .inFlight, attemptsUsed: 1, budget: 3).attemptCountLabel,
            "1/3"
        )
        XCTAssertEqual(
            CiFailureBadge(state: .exhausted, attemptsUsed: 3, budget: 3).attemptCountLabel,
            "3"
        )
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
        task.ciRequiredState = "success"
        task.mergeQueueState = "queued"
        task.mergeQueueDetail = #"{"position":1,"state":"AWAITING_CHECKS"}"#
        XCTAssertEqual(status(task, .merge).position, 1)
        XCTAssertTrue(status(task, .merge).summary.contains("position 1"))
        task.mergeQueueState = nil
        task.ciRequiredState = "fail"
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "CI", statusLine: "Merge queue rejected due to failing checks",
            tooltip: "Build failed")
        task.ciRequiredDetail = #"[{"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/example/builds/0"},{"name":"merge-group","conclusion":"FAILURE","target_url":"https://buildkite.com/example/builds/1","surface":"merge_queue","pr_head_ci_state":"success"}]"#
        let ciStatus = status(task, .ci)
        XCTAssertEqual(ciStatus.tone, .good)
        XCTAssertEqual(ciStatus.checks.count, 1)
        XCTAssertEqual(ciStatus.checks.first?.state, .passed)
        XCTAssertEqual(ciStatus.checks.first?.statusLabel, "passed")
        XCTAssertEqual(ciStatus.checks.first?.url?.absoluteString, "https://buildkite.com/example/builds/0")
        XCTAssertEqual(ciStatus.distinctBlocker?.text, "Merge queue: rejected due to failing merge-group checks")
        XCTAssertEqual(ciStatus.distinctBlocker?.builds.first?.url.absoluteString, "https://buildkite.com/example/builds/1")
        XCTAssertEqual(status(task, .merge).tone, .attention)
        XCTAssertEqual(status(task, .merge).symbol, "nosign")
        XCTAssertEqual(status(task, .merge).builds.first?.url.absoluteString, "https://buildkite.com/example/builds/1")
        XCTAssertTrue(status(task, .merge).detail.contains("Current head checks passed on the pull request."))
        task.mergeBlockingState = .init(kind: MergeBlockingKind.queueRejected,
            badgeLabel: "Rejected", statusLine: "Removed by policy", tooltip: "Build failed")
        XCTAssertEqual(status(task, .merge).tone, .attention)
        XCTAssertEqual(status(task, .merge).symbol, "nosign")
        task.mergeIntent = WorkMergeIntent(status: "active")
        XCTAssertEqual(status(task, .merge).tone, .progress)
    }

    func testCIPopoverListsPassedFailedAndPendingChecksAndSeparatesMergeConflict() {
        var task = task()
        task.ciRequiredState = "in_progress"
        task.prMergeableState = "conflicting"
        task.mergeBlockingState = .init(
            kind: MergeBlockingKind.conflict,
            badgeLabel: "Conflict",
            statusLine: "Pull request has merge conflicts",
            tooltip: "This pull request has merge conflicts with its base branch."
        )
        task.ciRequiredDetail = #"""
        [
            {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/1"},
            {"name":"buildkite/mono/bazel-build-test","state":"pending","status_label":"running","target_url":"https://buildkite.com/spinyfin/mono/builds/2"},
            {"name":"buildkite/mono/mac-app-build","state":"failed","status_label":"failed","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/3"}
        ]
        """#
        let ciStatus = status(task, .ci)
        XCTAssertEqual(ciStatus.checks.count, 3)
        XCTAssertEqual(ciStatus.checks[0].markerSymbol, "checkmark.circle.fill")
        XCTAssertEqual(ciStatus.checks[0].markerColor, .green)
        XCTAssertEqual(ciStatus.checks[0].statusLabel, "passed")
        XCTAssertEqual(ciStatus.checks[1].markerSymbol, "clock")
        XCTAssertEqual(ciStatus.checks[1].markerColor, .secondary)
        XCTAssertEqual(ciStatus.checks[1].statusLabel, "running")
        XCTAssertEqual(ciStatus.checks[2].markerSymbol, "xmark.circle.fill")
        XCTAssertEqual(ciStatus.checks[2].markerColor, .red)
        XCTAssertEqual(ciStatus.checks[2].statusLabel, "failed")
        XCTAssertEqual(ciStatus.distinctBlocker?.text, "Merge conflict: pull request conflicts with base branch")
        XCTAssertEqual(ciStatus.distinctBlocker?.tone, .attention)

        let host = NSHostingView(rootView: WorkCardStatusPopoverContent(status: ciStatus))
        XCTAssertGreaterThan(host.fittingSize.width, 0)
        XCTAssertGreaterThan(host.fittingSize.height, 0)
    }

    func testSupersededRemediationNeverMarksAutomaticRepairStopped() {
        var task = task()
        task.ciRequiredState = "fail"
        let prURL = task.prURL!
        for reason in ["merge_queue_trigger_superseded", "new_head_sha_inflight", "superseded_by_resolved_ci"] {
            let entry = EngineAttemptListEntry(
                id: "cir_sup", productID: "product", createdAt: "100", extra: [:],
                kind: "ci", prURL: prURL, status: "abandoned", failureReason: reason,
                finishedAt: "101", startedAt: "100", workItemID: task.id
            )
            XCTAssertNil(ChatViewModel.effectiveCiRepairStatus(for: task, in: [entry]), reason)
        }
        let oldHeadEntry = EngineAttemptListEntry(
            id: "cir_old", productID: "product", createdAt: "100",
            extra: ["repair_stopped": "false"], kind: "ci", prURL: prURL,
            status: "failed", failureReason: "worker_failed",
            finishedAt: "101", startedAt: "100", workItemID: task.id
        )
        XCTAssertNil(ChatViewModel.effectiveCiRepairStatus(for: task, in: [oldHeadEntry]))
        let missingFlagEntry = EngineAttemptListEntry(
            id: "cir_missing", productID: "product", createdAt: "100", extra: [:],
            kind: "ci", prURL: prURL, status: "failed", failureReason: "worker_failed",
            finishedAt: "101", startedAt: "100", workItemID: task.id
        )
        XCTAssertNil(ChatViewModel.effectiveCiRepairStatus(for: task, in: [missingFlagEntry]))
        let currentStoppedEntry = EngineAttemptListEntry(
            id: "cir_cur", productID: "product", createdAt: "100",
            extra: ["repair_stopped": "true"], kind: "ci", prURL: prURL,
            status: "abandoned", failureReason: "triage_unfixable",
            finishedAt: "101", startedAt: "100", workItemID: task.id
        )
        XCTAssertEqual(ChatViewModel.effectiveCiRepairStatus(for: task, in: [currentStoppedEntry]), "abandoned")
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
            XCTAssertEqual(merge.shaComparison, .init(approved: "97039ca", decided: "8d2a356"))
            XCTAssertEqual(merge.detail, "Conflict cleared automatically.\nReview state unknown")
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
        let recorded = OSAllocatedUnfairLock(initialState: [AIReviewPopoverDiagnostics.MissingFindingCountRecord]())
        AIReviewPopoverDiagnostics.resetForTesting()
        AIReviewPopoverDiagnostics.setObserverForTesting { record in
            recorded.withLock { $0.append(record) }
        }
        defer {
            AIReviewPopoverDiagnostics.setObserverForTesting(nil)
            AIReviewPopoverDiagnostics.resetForTesting()
        }
        task.aiReviewState = "reviewed_with_findings"
        let missingCountDetail = status(task, .aiReview).detail
        XCTAssertTrue(missingCountDetail.contains("Findings: see review"), missingCountDetail)
        XCTAssertFalse(missingCountDetail.localizedCaseInsensitiveContains("engine"), missingCountDetail)
        XCTAssertFalse(missingCountDetail.localizedCaseInsensitiveContains("missing"), missingCountDetail)
        XCTAssertEqual(recorded.withLock { $0.count }, 1)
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
            badgeLabel: "CI", statusLine: "Merge queue rejected due to failing checks", tooltip: "Build failed")
        XCTAssertEqual(status(task, .merge).tone, .attention)
        XCTAssertEqual(status(task, .merge).summary, "Merge: Merge queue rejected due to failing checks")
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
        XCTAssertEqual(status(task, .merge).summary, "Merge: see pull request", "Closing a work item does not prove a PR merged")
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
                XCTAssertTrue(worker.findingDetails.contains("Running tests"))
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
        XCTAssertEqual(worker.workerRunID, "worker")
        XCTAssertTrue(worker.attachedWorkers.isEmpty)
    }

    func testWorkerPopoverListsReviewBatchMembersAndSuppressesUnknownIdentity() {
        var task = task()
        task.aiReviewState = "reviewing"
        let runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: "running", runStatus: "running",
            executionID: "row-exec", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
        let now = WorkerStaleness.parse("2026-12-05T23:10:00Z")!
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
        let worker = status(task, .worker, context: .init(
            column: .review, runtime: runtime, attachedWorkers: reviewers, now: now
        ))
        XCTAssertEqual(worker.summary, "Workers: Chekov, Seven")
        XCTAssertNil(worker.popoverTitle)
        XCTAssertEqual(worker.workerCount, 2)
        XCTAssertEqual(worker.iconBadgeText, "2")
        XCTAssertFalse(worker.summary.contains("identity not yet reported"))
        XCTAssertEqual(worker.attachedWorkers.map(\.displayName), ["Chekov", "Seven"])
        XCTAssertEqual(worker.attachedWorkers.map(\.headline), ["Worker: Chekov (Reviewing)", "Worker: Seven (Reviewing)"])
        XCTAssertEqual(worker.attachedWorkers.map(\.role), ["Reviewing", "Reviewing"])
        XCTAssertEqual(worker.attachedWorkers.map(\.runId), ["review-0", "review-1"])
        XCTAssertEqual(worker.attachedWorkers.map(\.model), ["grok-4", "grok-4"])
        XCTAssertEqual(worker.attachedWorkers.map(\.activity), [
            "Agent is actively working", "Agent is actively working",
        ])
        XCTAssertEqual(BossCardStatusCapture.workerPopoverStatus().attachedWorkers.map(\.displayName),
                       ["Chekov", "Seven"])
        XCTAssertEqual(BossCardStatusCapture.workerPopoverStatus().attachedWorkers.map(\.headline),
                       ["Worker: Chekov (Reviewing)", "Worker: Seven (Reviewing)"])
    }

    func testAttachedWorkersMergeIncludesRevisionWorkerAndDropsTerminated() {
        let live = WorkerLiveState(
            name: "Data", slotId: 2, runId: "row", model: "grok-4", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            agentType: "coding"
        )
        let duplicateReviewer = WorkerLiveState(
            name: "Data", slotId: 2, runId: "row", model: "grok-4", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            agentType: "coding"
        )
        let reviewer = WorkerLiveState(
            name: "Chekov", slotId: 5, runId: "review", model: "grok-4", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            agentType: "review", executionKind: "pr_review"
        )
        let revision = WorkerLiveState(
            name: "Seven", slotId: 3, runId: "rev", model: "grok-4", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            agentType: "coding"
        )
        let finished = WorkerLiveState(
            name: "Spock", slotId: 9, runId: "done", model: "grok-4", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .terminated,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
        )
        let merged = WorkCardAttachedWorkers.merge(
            liveState: live,
            reviewers: [duplicateReviewer, reviewer, finished],
            revisionWorkers: [revision]
        )
        XCTAssertEqual(merged.map(\.runId), ["row", "rev", "review"])
        XCTAssertEqual(
            WorkCardAttachedWorkers.role(for: live, resolvingConflict: true),
            "Resolving conflict"
        )
        XCTAssertEqual(
            WorkCardAttachedWorkers.role(for: reviewer, resolvingConflict: true),
            "Reviewing"
        )
    }

    func testReviewCardRenderStateUsesReviewBatchMembersForWorkerPopover() {
        let model = ChatViewModel(socketPath: "/tmp/worker-popover-\(UUID().uuidString).sock")
        var task = task()
        task.status = "in_review"
        task.aiReviewState = "reviewing"
        task.aiReviewing = true
        model.choresByProductID = [task.productID: [task]]
        model.taskRuntimesByID = [task.id: WorkTaskRuntime(
            workItemID: task.id, executionStatus: "running", runStatus: "running",
            executionID: "row-exec", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil
        )]
        let reviewers = ["Chekov", "Seven"].enumerated().map { index, name in
            WorkerLiveState(
                name: name, slotId: 4 + index, runId: "review-\(index)", model: "grok-4",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
                activity: .working, liveStatus: nil, liveStatusAt: nil,
                recoveryStatus: nil, tmuxHosted: true, agentType: "review",
                reviewStage: "reviewers", executionKind: "pr_review",
                workItemId: task.id, prURL: task.prURL
            )
        }
        model.liveWorkerStates.update(states: reviewers)
        model.presentationUpdates.flush()
        let row = WorkCardRenderState(model: model, id: task.id, column: .review, style: .classic)
        model.presentationUpdates.flush()
        let worker = row.value!.snapshot.statuses.first { $0.id == .worker }!
        XCTAssertEqual(worker.attachedWorkers.map(\.displayName), ["Chekov", "Seven"])
        XCTAssertEqual(worker.attachedWorkers.map(\.role), ["Reviewing", "Reviewing"])
        XCTAssertEqual(worker.workerCount, 2)
        XCTAssertFalse(worker.summary.contains("identity not yet reported"))
        XCTAssertEqual(worker.attachedWorkers.map(\.runId), ["review-0", "review-1"])
    }

    func testReviewCardRenderStateIncludesActiveRevisionWorkerAndFocusRunIDs() {
        let model = ChatViewModel(socketPath: "/tmp/revision-worker-\(UUID().uuidString).sock")
        var parent = task(id: "task_parent")
        parent.status = "in_review"
        parent.hasInProgressRevision = true
        var folded = WorkTask(
            id: "task_folded", productID: parent.productID, projectID: nil, kind: "revision",
            name: "Folded review revision", description: "", status: "in_review",
            priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-05T12:00:00Z", updatedAt: "2026-12-05T12:00:00Z",
            parentTaskId: parent.id, revisionSeq: 1
        )
        folded.boardFoldedRevision = true
        var active = WorkTask(
            id: "task_active_rev", productID: parent.productID, projectID: nil, kind: "revision",
            name: "Active revision on the PR", description: "", status: "active",
            priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-05T12:30:00Z", updatedAt: "2026-12-05T12:30:00Z",
            parentTaskId: parent.id, revisionSeq: 2
        )
        active.boardFoldedRevision = false
        model.choresByProductID = [parent.productID: [parent]]
        model.productLevelRevisionsByProductID = [parent.productID: [folded, active]]
        model.taskRuntimesByID = [
            active.id: WorkTaskRuntime(
                workItemID: active.id, executionStatus: "running", runStatus: "running",
                executionID: "rev-exec", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil
            ),
        ]
        model.liveWorkerStates.update(states: [
            WorkerLiveState(
                name: "Seven", slotId: 3, runId: "rev-exec", model: "grok-4",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
                activity: .working, liveStatus: "Editing the PR", liveStatusAt: nil,
                recoveryStatus: nil, tmuxHosted: true, agentType: "coding",
                workItemId: active.id
            ),
        ])
        model.presentationUpdates.flush()
        let row = WorkCardRenderState(model: model, id: parent.id, column: .review, style: .classic)
        model.presentationUpdates.flush()
        let worker = row.value!.snapshot.statuses.first { $0.id == .worker }!
        XCTAssertEqual(model.inReviewRevisions(forParentTaskID: parent.id).map(\.id), [folded.id])
        XCTAssertEqual(model.activeRevisions(forParentID: parent.id).map(\.id), [active.id])
        XCTAssertEqual(worker.attachedWorkers.map(\.displayName), ["Seven"])
        XCTAssertEqual(worker.attachedWorkers.map(\.headline), ["Worker: Seven (Working)"])
        XCTAssertEqual(worker.attachedWorkers.map(\.runId), ["rev-exec"])
        XCTAssertEqual(worker.workerCount, nil)
        XCTAssertFalse(worker.summary.contains("identity not yet reported"))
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

    func testCIInfraClassificationRendersInPopoverWithoutMarkingGreen() {
        var task = task()
        task.ciRequiredState = "fail"
        task.ciRequiredDetail = #"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#
        task.ciFailureClassifications = [
            WorkCiFailureClassification(
                id: "cfc_1",
                checkName: "bazel-build-test",
                buildId: "32156",
                jobId: "job-1",
                host: "rascal",
                verdict: "infra",
                decision: "retried",
                matchedSignature: "disk_full",
                signalLabel: "disk full",
                sameHostRetry: false,
                refundedAttemptId: nil,
                displaySummary: "Infrastructure failure on rascal (disk full): retried, no attempt used"
            ),
        ]
        let ci = status(task, .ci)
        XCTAssertEqual(ci.tone, .pending, "failed check under infra retry must stay amber, never green")
        XCTAssertNotEqual(ci.tone, .good)
        XCTAssertTrue(ci.detail.contains("Infrastructure failure on rascal (disk full): retried, no attempt used"))
        XCTAssertTrue(ci.detail.contains("bazel-build-test: FAILURE"))

        // While the retried build is running, the popover keeps showing why it was retried.
        task.ciRequiredState = "in_progress"
        let running = status(task, .ci)
        XCTAssertEqual(running.tone, .progress)
        XCTAssertTrue(running.detail.contains("Infrastructure failure on rascal (disk full): retried, no attempt used"))

        // A running or successful retry that landed on the same host surfaces the same-host summary.
        let sameHostSummary = "Infrastructure failure on rascal (disk full): retried on same host (rascal), no attempt used"
        task.ciFailureClassifications = [
            WorkCiFailureClassification(
                id: "cfc_2",
                checkName: "bazel-build-test",
                buildId: "32156",
                jobId: "job-1",
                host: "rascal",
                retryHost: "rascal",
                verdict: "infra",
                decision: "retried",
                matchedSignature: "disk_full",
                signalLabel: "disk full",
                sameHostRetry: true,
                refundedAttemptId: nil,
                displaySummary: sameHostSummary
            ),
        ]
        task.ciRequiredState = "in_progress"
        XCTAssertTrue(status(task, .ci).detail.contains(sameHostSummary))

        task.ciRequiredState = "success"
        task.ciRequiredDetail = nil
        let passed = status(task, .ci)
        XCTAssertEqual(passed.tone, .good)
        XCTAssertTrue(passed.detail.contains(sameHostSummary))

        let coordinatorSummary = "Background coordinator judged this infrastructure: network reset fetching crates; retried"
        task.ciRequiredState = "fail"
        task.ciRequiredDetail = #"[{"name":"bazel-build-test","conclusion":"FAILURE"}]"#
        task.ciFailureClassifications = [
            WorkCiFailureClassification(
                id: "cfc_3",
                checkName: "bazel-build-test",
                buildId: "32157",
                jobId: "job-2",
                host: "rascal",
                verdict: "infra",
                decision: "retried",
                matchedSignature: "bg_coordinator",
                signalLabel: "network reset fetching crates",
                sameHostRetry: false,
                refundedAttemptId: nil,
                displaySummary: coordinatorSummary
            ),
        ]
        XCTAssertTrue(status(task, .ci).findingDetails.contains(coordinatorSummary))
        task.ciRequiredState = "success"
        task.ciRequiredDetail = nil
        XCTAssertTrue(status(task, .ci).findingDetails.contains(coordinatorSummary))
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
        for (reason, tone) in [("dependency", WorkCardStatus.Tone.pending), ("human", .attention)] {
            let context = WorkCardSnapshotContext(column: .review, inReviewRevisions: [
                .init(id: "revision", revisionSeq: 1, name: "Fix", revisionParentPrUrl: task.prURL, blockedReason: reason)
            ])
            XCTAssertEqual(status(task, .revision, context: context).tone, tone)
        }
    }

    func testMergeRequestWithoutVerifiedQueueURLShowsOnlyPullRequest() {
        for queueState: String? in [nil, "auto_merge_enabled", "queued"] {
            var directMerge = task()
            directMerge.mergeIntent = WorkMergeIntent(status: "active")
            directMerge.mergeQueueState = queueState
            directMerge.mergeQueueDetail = #"{"source":"github","queue_url":null}"#
            let merge = status(directMerge, .merge)
            XCTAssertEqual(merge.link?.absoluteString, directMerge.prURL)
            XCTAssertNil(merge.secondaryLink)
            XCTAssertNil(merge.secondaryLinkTitle)
        }
    }

    func testMergeQueueLinkShownWhenQueuedOrPendingForGitHubAndTrunk() {
        var githubQueued = task()
        githubQueued.mergeQueueState = "queued"
        githubQueued.mergeQueueDetail = #"{"source":"github","position":3,"state":"QUEUED","queue_url":"https://github.com/spinyfin/mono/queue/main"}"#
        let ghStatus = status(githubQueued, .merge)
        XCTAssertEqual(ghStatus.secondaryLinkTitle, "Open merge queue")
        XCTAssertEqual(ghStatus.secondaryLink?.absoluteString, "https://github.com/spinyfin/mono/queue/main")

        var githubPending = task()
        githubPending.mergeQueueState = "auto_merge_enabled"
        githubPending.mergeQueueDetail = #"{"source":"github","queue_url":"https://github.com/spinyfin/mono/queue/release/v2"}"#
        let pendingStatus = status(githubPending, .merge)
        XCTAssertEqual(pendingStatus.secondaryLinkTitle, "Open merge queue")
        XCTAssertEqual(pendingStatus.secondaryLink?.absoluteString, "https://github.com/spinyfin/mono/queue/release/v2")

        var trunkQueued = task()
        trunkQueued.mergeQueueState = "queued"
        trunkQueued.mergeQueueDetail = #"{"source":"trunk","position":1,"state":"testing","queue_url":"https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e"}"#
        let trunkStatus = status(trunkQueued, .merge)
        XCTAssertEqual(trunkStatus.secondaryLinkTitle, "Open merge queue")
        XCTAssertEqual(
            trunkStatus.secondaryLink?.absoluteString,
            "https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e"
        )

        var trunkTerminal = task()
        trunkTerminal.mergeQueueState = "queued"
        trunkTerminal.mergeQueueDetail = #"{"source":"trunk","state":"failed","queue_url":"https://app.trunk.io/flunge/merge-queue/c1478ade-ef63-4ba9-86de-b45801e5fb5e"}"#
        XCTAssertNil(status(trunkTerminal, .merge).secondaryLink)

        var merged = task()
        merged.mergeQueueDetail = #"{"source":"github","state":"merged","queue_url":"https://github.com/spinyfin/mono/queue/main"}"#
        XCTAssertNil(status(merged, .merge).secondaryLink)
    }

    func testMergeQueueLinkShownForEnginePendingWaitingOptimisticAndTrunkWithoutCheckRun() {
        // 1. Locally-waiting GitHub merge intent: mergeQueueState is nil, mergeIntent is active,
        //    engine emits pending_github_detail JSON (`{"source":"github","queue_url":"..."}`).
        var waitingForChecks = task()
        waitingForChecks.mergeQueueState = nil
        waitingForChecks.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "sha-waiting")
        waitingForChecks.mergeQueueDetail = #"{"source":"github","queue_url":"https://github.com/spinyfin/mono/queue/main"}"#
        let waitingStatus = status(waitingForChecks, .merge)
        XCTAssertEqual(waitingStatus.secondaryLinkTitle, "Open merge queue")
        XCTAssertEqual(waitingStatus.secondaryLink?.absoluteString, "https://github.com/spinyfin/mono/queue/main")

        // 2. Optimistic GitHub merge request (`queued_no_position_detail_with_url`).
        var optimisticGithub = task()
        optimisticGithub.mergeQueueState = "queued"
        optimisticGithub.mergeQueueDetail = #"{"source":"github","position":null,"state":null,"enqueued_at":null,"section_order":500000,"queue_url":"https://github.com/spinyfin/mono/queue/main"}"#
        let optimisticStatus = status(optimisticGithub, .merge)
        XCTAssertEqual(optimisticStatus.secondaryLinkTitle, "Open merge queue")
        XCTAssertEqual(optimisticStatus.secondaryLink?.absoluteString, "https://github.com/spinyfin/mono/queue/main")

        // 3. Trunk-queued PR before any Trunk check run has appeared: the
        //    engine omits `queue_url` rather than linking to app.trunk.io.
        var trunkNoCheckRun = task()
        trunkNoCheckRun.mergeQueueState = "queued"
        trunkNoCheckRun.mergeQueueDetail = #"{"source":"trunk","state":"pending"}"#
        let trunkNoUrlStatus = status(trunkNoCheckRun, .merge)
        XCTAssertNil(trunkNoUrlStatus.secondaryLink)
        XCTAssertNil(trunkNoUrlStatus.secondaryLinkTitle)
    }

    func testFormatPopoverTimestampUsesLocalTimeAndRelative() {
        let tz = TimeZone(identifier: "America/Chicago")!
        let locale = Locale(identifier: "en_US")
        let now = AutomationTime.parse("2026-12-06T04:52:41Z")!

        let sameDay = WorkCardStatus.formatPopoverTimestamp(
            "2026-12-06T04:40:41Z",
            prefix: "Queued",
            now: now,
            timeZone: tz,
            locale: locale
        )
        XCTAssertTrue(sameDay.hasPrefix("Queued 10:40"), "Expected local 10:40 PM, got: \(sameDay)")
        XCTAssertTrue(sameDay.contains("12 min"), "Expected 12 min ago, got: \(sameDay)")
        XCTAssertFalse(sameDay.contains("2026-12-06T04:40:41Z"))

        let earlierDay = WorkCardStatus.formatPopoverTimestamp(
            "2026-12-04T04:40:41Z",
            prefix: "Queued",
            now: now,
            timeZone: tz,
            locale: locale
        )
        XCTAssertTrue(earlierDay.contains("Dec 3, 2026"), "Expected date for earlier day, got: \(earlierDay)")
        XCTAssertTrue(earlierDay.contains("10:40"), "Expected local time for earlier day, got: \(earlierDay)")

        let invalid = WorkCardStatus.formatPopoverTimestamp(
            "not-a-timestamp",
            prefix: "Queued",
            now: now,
            timeZone: tz,
            locale: locale
        )
        XCTAssertEqual(invalid, "Queued at not-a-timestamp")
    }

    func testHistoryAndHumanReview() {
        var task = task()
        task.mergeQueueState = "queued"
        task.mergeQueueDetail = #"{"enqueued_at":"2026-12-03T10:00:00Z","state":"QUEUED"}"#
        let context = WorkCardSnapshotContext(column: .doing, showsConflictClearedBadge: true, showsCIAutoFixedBadge: true)
        XCTAssertTrue(status(task, .merge, context: context).detail.contains("Queued "))
        XCTAssertFalse(status(task, .merge, context: context).detail.contains("2026-12-03T10:00:00Z"))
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

    func testAIReviewPopoverFindingsCountAndSeverityBreakdown() {
        var withBreakdown = task()
        withBreakdown.aiReviewState = "reviewed_with_findings"
        withBreakdown.hasInProgressRevision = true
        withBreakdown.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 3 findings",
            systemImage: "exclamationmark.circle.fill",
            tooltip: "AI review found issues on the current PR head.",
            findingCount: 3,
            severityCounts: AIReviewSeverityCounts(critical: 0, high: 1, medium: 2, low: 0)
        )
        let breakdownStatus = status(withBreakdown, .aiReview)
        XCTAssertEqual(breakdownStatus.summary, "AI review: 3 findings")
        XCTAssertTrue(breakdownStatus.detail.contains("3 findings (1 high, 2 medium); revision queued or running"), breakdownStatus.detail)
        XCTAssertFalse(breakdownStatus.detail.localizedCaseInsensitiveContains("engine"), breakdownStatus.detail)
        XCTAssertFalse(breakdownStatus.detail.localizedCaseInsensitiveContains("missing"), breakdownStatus.detail)

        var singular = task()
        singular.aiReviewState = "reviewed_with_findings"
        singular.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 1 findings",
            systemImage: "exclamationmark.circle.fill",
            tooltip: "AI review found issues on the current PR head.",
            findingCount: 1
        )
        let singularStatus = status(singular, .aiReview)
        XCTAssertTrue(singularStatus.detail.contains("1 finding"), singularStatus.detail)
        XCTAssertFalse(singularStatus.detail.contains("1 findings"), singularStatus.detail)
        XCTAssertFalse(singularStatus.detail.localizedCaseInsensitiveContains("engine"), singularStatus.detail)

        var blockedOnly = task()
        blockedOnly.aiReviewState = "reviewed_with_findings"
        blockedOnly.hasInProgressRevision = true
        blockedOnly.inRevisionBlockedOnly = true
        blockedOnly.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 1 findings",
            systemImage: "exclamationmark.circle.fill",
            tooltip: "AI review found issues on the current PR head.",
            findingCount: 1
        )
        let blockedDetail = status(blockedOnly, .aiReview).detail
        XCTAssertTrue(blockedDetail.contains("1 finding; revision blocked"), blockedDetail)
        XCTAssertFalse(blockedDetail.contains("revision running"), blockedDetail)

        var engineRunning = task()
        engineRunning.aiReviewState = "reviewed_with_findings"
        engineRunning.hasInProgressRevision = true
        engineRunning.inProgressRevisionStatus = StatusReasonSummary(tone: "progress", summary: "running")
        engineRunning.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 1 findings",
            systemImage: "exclamationmark.circle.fill",
            tooltip: "AI review found issues on the current PR head.",
            findingCount: 1
        )
        let runningDetail = status(engineRunning, .aiReview).detail
        XCTAssertTrue(runningDetail.contains("1 finding; revision running"), runningDetail)
        XCTAssertFalse(runningDetail.contains("queued or running"), runningDetail)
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
            XCTAssertEqual(worker.detail, "gemini-4-neon-medium\n\(expectedActivity)")
            XCTAssertEqual(worker.findingDetails, ["Running Python analysis on review results"])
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
        reviewTask.aiReviewBadge = .init(
            label: "AI review: 3 findings",
            systemImage: "exclamationmark.shield.fill",
            tooltip: "Last reviewed abc1234; current head def5678",
            findingCount: 3,
            severityCounts: .init(high: 1, medium: 2)
        )
        let reviewWithFindings = status(reviewTask, .aiReview)
        XCTAssertEqual(
            reviewWithFindings.detail,
            "Last reviewed abc1234; current head def5678\n3 findings (1 high, 2 medium)"
        )
        XCTAssertEqual(reviewWithFindings.findingDetails, ["Unresolved findings remain."])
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
            XCTAssertEqual(reviewStatus.detail, "Last attempt at 10:00")
            XCTAssertEqual(reviewStatus.findingDetails, ["Review service unavailable."])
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
        let expectedQueued = WorkCardStatus.formatPopoverTimestamp("2026-12-03T10:00:00Z", prefix: "Queued")
        XCTAssertEqual(merged.detail, "\(expectedQueued)\nConflict cleared automatically.\nApproved")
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
        XCTAssertEqual(ended.shaComparison, .init(approved: "97039ca", decided: "8d2a356"))
        XCTAssertFalse(ended.detail.contains("97039ca → 8d2a356"))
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
        let revisionContext = WorkCardSnapshotContext(column: .review, inReviewRevisions: [
            .init(id: "rev-1", revisionSeq: 1, name: "Fix", revisionParentPrUrl: revisionTask.prURL, blockedReason: "dependency")
        ])
        let revision = status(revisionTask, .revision, context: revisionContext)
        XCTAssertEqual(revision.summary, "Revision: waiting for dependencies")
        XCTAssertEqual(revision.findingDetails, ["dependency"])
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
        nogWithoutPersona.attachedWorkers[0].persona = nil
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
        unknownWithoutPersona.attachedWorkers[0].persona = nil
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
        XCTAssertEqual(MergeGateFindingPresentation.lineKind(for: merge.findingDetails[0]), .bullet)
        XCTAssertEqual(MergeGateFindingPresentation.lineKind(for: merge.findingDetails[3]), .body)
        XCTAssertEqual(merge.shaComparison, .init(approved: "97039ca", decided: "8d2a356"))
        XCTAssertEqual(
            merge.detail,
            "Conflict cleared automatically.\nAI review: current head not reviewed"
        )
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testStructuredMergeGateFindingKeepsVerdictHeadingsAndBullets() {
        let structuredFinding = """
        Review before merging: The conflict-fix result dropped tests and reverted docs added to `.buildkite/steps/ci_test.py`.

        Differences:
        - Removed tests: `test_pull_request_checks_out_verified_github_merge_ref_before_bazel`, `merge_ref_has_a_stale_base`, `merge_ref_parents_are_missing`
        - Reverted docs: the comment explaining why the GitHub merge ref must be checked out before Bazel
        - Behavior change: the conflict-fix result restores the previous checkout path instead of using the verified merge ref

        Primary concern:
        The conflict-fix result undoes the original PR change's coverage for a stale or incomplete GitHub merge ref.

        Files:
        - `.buildkite/steps/ci_test.py`
        """
        var blockedTask = task()
        blockedTask.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "97039ca1234",
            decidedHeadSha: "8d2a3561234",
            detail: structuredFinding
        )
        blockedTask.mergeBlockingState = .init(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: structuredFinding,
            tooltip: structuredFinding
        )
        blockedTask.aiReviewState = "not_reviewed"
        let context = WorkCardSnapshotContext(column: .review, showsConflictClearedBadge: true)
        let merge = status(blockedTask, .merge, context: context)

        XCTAssertEqual(merge.popoverTitle, "Merge blocked: review needed")
        XCTAssertEqual(
            merge.findingSummary,
            "The conflict-fix result dropped tests and reverted docs added to `.buildkite/steps/ci_test.py`."
        )
        XCTAssertEqual(merge.findingDetails, [
            "Differences:",
            "- Removed tests: `test_pull_request_checks_out_verified_github_merge_ref_before_bazel`, `merge_ref_has_a_stale_base`, `merge_ref_parents_are_missing`",
            "- Reverted docs: the comment explaining why the GitHub merge ref must be checked out before Bazel",
            "- Behavior change: the conflict-fix result restores the previous checkout path instead of using the verified merge ref",
            "Primary concern:",
            "The conflict-fix result undoes the original PR change's coverage for a stale or incomplete GitHub merge ref.",
            "Files:",
            "- `.buildkite/steps/ci_test.py`",
        ])
        XCTAssertEqual(MergeGateFindingPresentation.lineKind(for: "Differences:"), .heading)
        XCTAssertEqual(MergeGateFindingPresentation.lineKind(for: "Primary concern:"), .heading)
        XCTAssertEqual(MergeGateFindingPresentation.lineKind(for: "Files:"), .heading)
        XCTAssertEqual(
            MergeGateFindingPresentation.lineKind(for: merge.findingDetails[1]),
            .bullet
        )
        XCTAssertEqual(
            MergeGateFindingPresentation.bulletText(merge.findingDetails[1]),
            "Removed tests: `test_pull_request_checks_out_verified_github_merge_ref_before_bazel`, `merge_ref_has_a_stale_base`, `merge_ref_parents_are_missing`"
        )
        XCTAssertFalse(merge.findingSummary?.contains("BEFORE") == true)
        XCTAssertFalse(merge.findingDetails.contains { $0.contains("BEFORE") || $0.contains("AFTER") })
        XCTAssertEqual(merge.shaComparison, .init(approved: "97039ca", decided: "8d2a356"))
        XCTAssertEqual(
            merge.detail,
            "Conflict cleared automatically.\nAI review: current head not reviewed"
        )
        XCTAssertEqual(merge.link?.absoluteString, "https://github.com/example/repo/pull/42")
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testShaComparisonFooterRendersMonospaceRunsAsStructuredPresentationData() {
        var stale = task()
        stale.aiReviewState = "not_reviewed"
        stale.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "9876543abcdef",
            decidedHeadSha: "112233445566",
            detail: "New commits pushed after approval."
        )
        let merge = status(stale, .merge)
        XCTAssertEqual(merge.shaComparison, .init(approved: "9876543", decided: "1122334"))
        XCTAssertFalse(merge.detail.contains("9876543 → 1122334"))
        XCTAssertTrue(merge.detail.contains("New commits pushed after approval."))

        let attributed = MergeGateFindingPresentation.shaComparisonAttributedString(
            for: WorkMergeIntent.ShaComparison(approved: "97039ca", decided: "8d2a356"),
            textStyle: .caption
        )
        XCTAssertEqual(String(attributed.characters), "97039ca → 8d2a356")
        XCTAssertFalse(String(attributed.characters).contains("\u{200B}"))

        let runs = Array(attributed.runs)
        XCTAssertEqual(runs.count, 3)
        XCTAssertEqual(String(attributed[runs[0].range].characters), "97039ca")
        XCTAssertEqual(runs[0].font, .system(.caption, design: .monospaced))
        XCTAssertEqual(String(attributed[runs[1].range].characters), " → ")
        XCTAssertEqual(runs[1].font, .system(.caption))
        XCTAssertEqual(String(attributed[runs[2].range].characters), "8d2a356")
        XCTAssertEqual(runs[2].font, .system(.caption, design: .monospaced))
    }

    func testStructuredMergeGateFindingSkipsLegacyProseHeuristics() {
        let structuredFinding = """
        Review before merging: The conflict-fix result changed error handling in `foo.rs`.

        Differences:
        - Removed check: guards against empty input (`foo.rs`)
        - Behavior change: returns early; - retains the fallback path. 1. skips the retry loop

        Primary concern:
        The retry path is bypassed (`foo.rs`).

        Files:
        - `src/foo.rs`
        """
        let parsed = MergeGateFindingPresentation.parse(rawText: structuredFinding, isReviewGate: true)
        XCTAssertEqual(parsed.summary, "The conflict-fix result changed error handling in `foo.rs`.")
        XCTAssertEqual(parsed.details, [
            "Differences:",
            "- Removed check: guards against empty input (`foo.rs`)",
            "- Behavior change: returns early; - retains the fallback path. 1. skips the retry loop",
            "Primary concern:",
            "The retry path is bypassed (`foo.rs`).",
            "Files:",
            "- `src/foo.rs`",
        ])
    }

    func testBacktickSpansRenderMonospaceWithoutHyphenationAtNarrowWidths() {
        let identifier = "test_pull_request_checks_out_verified_github_merge_ref_before_bazel"
        let expectedSegmented =
            "test_\u{200B}pull_\u{200B}request_\u{200B}checks_\u{200B}out_\u{200B}verified_\u{200B}github_\u{200B}merge_\u{200B}ref_\u{200B}before_\u{200B}bazel"
        XCTAssertEqual(
            MergeGateFindingPresentation.insertBreakOpportunities(in: identifier),
            expectedSegmented
        )

        let input = "Removed tests: `\(identifier)` in `.buildkite/steps/ci_test.py`."
        let ns = MergeGateFindingPresentation.nsAttributedString(for: input, textStyle: .caption)
        XCTAssertFalse(ns.string.contains("`"))
        XCTAssertTrue(ns.string.contains(expectedSegmented))
        XCTAssertTrue(ns.string.contains(".\u{200B}buildkite/\u{200B}steps/\u{200B}ci_\u{200B}test.\u{200B}py"))

        let style = ns.attribute(.paragraphStyle, at: 0, effectiveRange: nil) as? NSParagraphStyle
        XCTAssertEqual(style?.hyphenationFactor, 0)
        XCTAssertEqual(style?.lineBreakMode, .byWordWrapping)
        XCTAssertEqual(style?.lineBreakStrategy, [])

        let codeRange = (ns.string as NSString).range(of: expectedSegmented)
        XCTAssertNotEqual(codeRange.location, NSNotFound)
        let codeFont = ns.attribute(.font, at: codeRange.location, effectiveRange: nil) as? NSFont
        XCTAssertNotNil(codeFont)
        XCTAssertTrue(codeFont?.fontDescriptor.symbolicTraits.contains(.monoSpace) == true)

        // Layout-level verification across narrow popover widths: AppKit wraps at
        // `_` boundaries and never inserts `-` or splits `before` mid-word.
        let textView = MergeGateFindingNSTextView.makeReadOnly()
        textView.updateContent(text: "Removed tests: `\(identifier)`", textStyle: .caption, foregroundColor: .labelColor)
        for width in [CGFloat(220), 260, 300, 360] {
            let lines = textView.laidOutLines(forWidth: width)
            XCTAssertGreaterThan(lines.count, 1, "expected wrapping at width \(width)")
            for line in lines {
                let visible = MergeGateFindingPresentation.stripBreakOpportunities(from: line)
                XCTAssertFalse(visible.contains("-"), "unexpected hyphen at width \(width): \(visible)")
                XCTAssertFalse(visible.hasSuffix("be"), "word split mid-token at width \(width): \(visible)")
                XCTAssertFalse(visible.hasPrefix("fore"), "word split mid-token at width \(width): \(visible)")
            }
            let rejoined = MergeGateFindingPresentation.stripBreakOpportunities(from: lines.joined())
            XCTAssertEqual(rejoined, "Removed tests: \(identifier)")
        }
    }

    func testCopyingMergeGateFindingStripsZeroWidthSpaces() {
        let identifier = "test_pull_request_checks_out_verified_github_merge_ref_before_bazel"
        let path = ".buildkite/steps/ci_test.py"
        let input = "Removed tests: `\(identifier)` in `\(path)`."

        let textView = MergeGateFindingNSTextView.makeReadOnly()
        textView.updateContent(text: input, textStyle: .caption, foregroundColor: .labelColor)
        XCTAssertTrue(textView.string.contains("\u{200B}"), "displayed text carries break opportunities")

        // Select just the identifier (including its internal U+200B break opportunities) and copy.
        let segmentedIdentifier = MergeGateFindingPresentation.insertBreakOpportunities(in: identifier)
        let idRange = (textView.string as NSString).range(of: segmentedIdentifier)
        XCTAssertNotEqual(idRange.location, NSNotFound)
        textView.setSelectedRange(idRange)

        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        textView.copyPasteboard = pasteboard

        // Exercise the Cmd-C / context-menu Copy responder action directly.
        textView.copy(nil)
        XCTAssertEqual(pasteboard.string(forType: .string), identifier)
        XCTAssertFalse(pasteboard.string(forType: .string)?.contains("\u{200B}") == true)

        // Exercise the singular writeSelection(to:type:) entry point directly.
        pasteboard.clearContents()
        XCTAssertFalse(textView.writeSelection(to: pasteboard, type: .rtf))
        XCTAssertTrue(textView.writeSelection(to: pasteboard, type: .string))
        XCTAssertEqual(pasteboard.string(forType: .string), identifier)
        XCTAssertFalse(pasteboard.string(forType: .string)?.contains("\u{200B}") == true)

        // Select the entire line and exercise writeSelection(to:types:).
        textView.setSelectedRange(NSRange(location: 0, length: (textView.string as NSString).length))
        XCTAssertTrue(textView.writeSelection(to: pasteboard, types: [.string]))
        XCTAssertEqual(pasteboard.string(forType: .string), "Removed tests: \(identifier) in \(path).")
        XCTAssertFalse(pasteboard.string(forType: .string)?.contains("\u{200B}") == true)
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
        XCTAssertEqual(rev.findingDetails, ["Add parser support — isse#259 (in review)"])
        XCTAssertEqual(rev.blockerLinks.count, 1)
        XCTAssertEqual(rev.blockerLinks[0].name, "Open isse#259 (in review)")
        XCTAssertEqual(rev.blockerLinks[0].url.absoluteString, "https://github.com/brianduff/isse/pull/259")
        assertNoBodyLineRepeatsTitle(rev)
    }

    func testSkippedReviewSummariesUseTheEngineDecision() {
        for (state, label, outcome, expected) in [
            ("reviewed_all_clear", "AI review: clean (unchanged)", "skipped_noop_clean",
             "AI review: clean (unchanged from reviewed head)"),
            ("review_not_required", "AI review: cycle limit reached", "skipped_cycle_cap",
             "AI review: cycle limit reached"),
            ("review_not_required", "AI review: not verified clean", "skipped_noop",
             "AI review: not verified clean"),
        ] {
            var card = task()
            card.aiReviewState = state
            card.aiReviewBadge = .init(label: label, systemImage: "minus.circle",
                                      tooltip: "No automatic review is queued.",
                                      skipGateOutcome: outcome)
            let ai = status(card, .aiReview, context: .init(column: .review))
            XCTAssertEqual(ai.summary, expected)
            XCTAssertFalse(ai.summary.contains("pool full"))
            XCTAssertFalse(ai.summary.contains("reservation"))
        }
    }

    func testNotReviewedSkipWaitDoesNotShowPoolFullOrReservation() {
        for (label, outcome) in [
            ("AI review: cycle limit reached", "skipped_cycle_cap"),
            ("AI review: not verified clean", "skipped_noop"),
        ] {
            var card = task()
            card.aiReviewState = "not_reviewed"
            card.aiReviewBadge = .init(label: label, systemImage: "minus.circle",
                                      tooltip: "No automatic review is queued.",
                                      skipGateOutcome: outcome)
            let runtime = WorkTaskRuntime(
                workItemID: card.id,
                executionStatus: "waiting_review",
                runStatus: nil,
                executionID: "exec_skip",
                dispatchRetryAt: nil,
                dispatchWaitReason: "human_review",
                dispatchWaitSince: nil,
                dispatchWaitLabel: "AI review skipped: start a review explicitly"
            )
            let context = WorkCardSnapshotContext(column: .review, runtime: runtime)
            let ai = status(card, .aiReview, context: context)
            XCTAssertEqual(ai.summary, label)
            XCTAssertFalse(ai.summary.contains("pool full"), ai.summary)
            XCTAssertFalse(ai.summary.contains("reservation"), ai.summary)
        }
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
            dispatchWaitLabel: "waiting for a review reservation (last admission attempt: review pool full)"
        )
        let liveLine = WorkCardLiveStatus.resolve(task: card, column: .review, runtime: runtime, liveState: nil)
        XCTAssertEqual(liveLine, "Waiting — waiting for a review reservation (last admission attempt: review pool full)")

        let context = WorkCardSnapshotContext(column: .review, runtime: runtime, liveStatus: liveLine)
        let ai = status(card, .aiReview, context: context)
        XCTAssertEqual(ai.tone, .progress)
        XCTAssertEqual(ai.summary, "AI review: waiting for a review reservation (last admission attempt: review pool full)")
        assertNoBodyLineRepeatsTitle(ai)

        let merge = status(card, .merge, context: context)
        XCTAssertTrue(merge.detail.contains("AI review: waiting for a review reservation (last admission attempt: review pool full)"), merge.detail)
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

    func testWaitChainLineJoinsHopsWithWaitsOn() {
        let findings = WaitBlockerRef(
            workItemID: "task_findings",
            productID: "fixture",
            title: "Fix review findings",
            status: "blocked"
        )
        let root = WaitBlockerRef(
            workItemID: "task_dep",
            productID: "fixture",
            title: "Check design_investigation_model in effort compatibility test",
            status: "in_review",
            prLabel: "mono#4339",
            stateLabel: "ready to merge",
            nextActor: "human"
        )
        XCTAssertNil(WorkCardWaitingMetadata.chainLine([]))
        XCTAssertNil(WorkCardWaitingMetadata.chainLine([root]))
        XCTAssertEqual(
            WorkCardWaitingMetadata.chainLine([findings, root]),
            "'Fix review findings' waits on mono#4339 'Check design_investigation_model in effort compatibility test'"
        )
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

    func testQueueRejectedMergeGateDeduplicatesFindingAndCapsLongSummary() {
        let longFinding = """
        Review before merging: The AFTER patch makes two notable changes beyond the approved feature across multiple CLI test modules and wire schemas that should be checked carefully before merging. (1) `operator_question_flags_require_a_complete_question_and_typed_answer` moved. (2) `progression_verbs_pin_their_wire_shapes` changed.
        """
        var blockedTask = task()
        blockedTask.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "e0049071234",
            decidedHeadSha: "72498e11234",
            detail: longFinding
        )
        blockedTask.mergeBlockingState = .init(
            kind: MergeBlockingKind.queueRejected,
            badgeLabel: "Queue rejected",
            statusLine: longFinding,
            tooltip: longFinding
        )
        blockedTask.aiReviewState = "review_not_required"
        blockedTask.lastReviewedSha = "2a1fb2d1234"
        let merge = status(blockedTask, .merge)

        XCTAssertEqual(merge.popoverTitle, "Merge blocked: review needed")
        XCTAssertNotNil(merge.findingSummary)
        XCTAssertLessThanOrEqual(merge.findingSummary?.count ?? 0, 120)
        XCTAssertTrue(merge.findingSummary?.hasSuffix("…") == true)
        XCTAssertFalse(merge.findingDetails.isEmpty)
        XCTAssertFalse(merge.detail.contains("The AFTER patch makes two notable changes"))
        XCTAssertEqual(merge.shaComparison, .init(approved: "e004907", decided: "72498e1"))
        XCTAssertEqual(
            merge.detail,
            "AI review: none scheduled on current head (last reviewed 2a1fb2d)"
        )
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testOlderHeadQualifierAndNonBlockingClearedStaleIntent() {
        let annotated = "Review before merging (older head 72498e1, current head a73b10d): The AFTER patch dropped tests."
        var uncoveredTask = task()
        uncoveredTask.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "e0049071234",
            decidedHeadSha: "72498e11234",
            detail: "Review before merging: The AFTER patch dropped tests."
        )
        uncoveredTask.mergeBlockingState = .init(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: annotated,
            tooltip: annotated
        )
        uncoveredTask.aiReviewState = "not_reviewed"
        let uncoveredMerge = status(uncoveredTask, .merge)
        XCTAssertEqual(uncoveredMerge.popoverTitle, "Merge blocked: review needed (older head 72498e1, current head a73b10d)")
        XCTAssertEqual(uncoveredMerge.findingSummary, "The AFTER patch dropped tests.")

        // Once engine clears mergeBlockingState on a covered newer head, card is not alarming and
        // any remaining ended-intent warning stays behind disclosure with its older head named.
        var clearedTask = task()
        clearedTask.prMergeableState = "mergeable"
        clearedTask.aiReviewState = "review_not_required"
        clearedTask.lastReviewedSha = "2a1fb2d1234"
        clearedTask.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "e0049071234",
            decidedHeadSha: "72498e11234",
            staleHeadSha: "72498e11234",
            detail: "Review before merging: The AFTER patch dropped tests. (1) `operator_question_flags_require_a_complete_question_and_typed_answer` missing. (2) `effort_escalation_parses` missing."
        )
        clearedTask.mergeBlockingState = nil
        let clearedMerge = status(clearedTask, .merge)
        XCTAssertEqual(clearedMerge.tone, .neutral)
        XCTAssertEqual(clearedMerge.summary, "Merge: not requested")
        XCTAssertEqual(clearedMerge.findingSummary, "Older head 72498e1: The AFTER patch dropped tests.")
        XCTAssertEqual(clearedMerge.findingDetails, [
            "(1) `operator_question_flags_require_a_complete_question_and_typed_answer` missing.",
            "(2) `effort_escalation_parses` missing.",
        ])
        XCTAssertFalse(clearedMerge.detail.contains("The AFTER patch dropped tests"))
        XCTAssertEqual(clearedMerge.shaComparison, .init(approved: "e004907", decided: "72498e1"))
    }

    func testQueueRejectedKeepsDistinctNeedsReviewFindingOnce() {
        let queueLine = "Merge queue rejected; automatic retries exhausted"
        let reviewDetail = "Review before merging: The AFTER patch dropped tests that the approved head still has."
        var task = task()
        task.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "e0049071234",
            decidedHeadSha: "72498e11234",
            detail: reviewDetail
        )
        task.mergeBlockingState = .init(
            kind: MergeBlockingKind.queueRejected,
            badgeLabel: "Queue rejected",
            statusLine: queueLine,
            tooltip: queueLine
        )
        task.aiReviewState = "review_not_required"
        let merge = status(task, .merge)
        let combined = ([
            merge.summary,
            merge.popoverTitle ?? "",
            merge.findingSummary ?? "",
        ] + merge.findingDetails + [merge.detail]).joined(separator: "\n")
        XCTAssertEqual(combined.components(separatedBy: queueLine).count - 1, 1)
        XCTAssertEqual(combined.components(separatedBy: "The AFTER patch dropped tests").count - 1, 1)
        XCTAssertTrue(merge.summary.contains(queueLine))
        XCTAssertEqual(merge.findingSummary, "The AFTER patch dropped tests that the approved head still has.")
        XCTAssertFalse(merge.detail.contains("The AFTER patch dropped tests"))
        XCTAssertEqual(merge.shaComparison, .init(approved: "e004907", decided: "72498e1"))
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testEngineStaleHeadFlagLabelsShortWarningAndSameHeadDoesNot() {
        let shortWarning = "Review before merging: Dropped a test."
        XCTAssertLessThanOrEqual(shortWarning.count, MergeGateFindingPresentation.maxInlineSummaryChars)

        var cleared = task()
        cleared.prMergeableState = "mergeable"
        cleared.aiReviewState = "review_not_required"
        cleared.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "e0049071234",
            decidedHeadSha: "72498e11234",
            staleHeadSha: "72498e11234",
            detail: shortWarning
        )
        let clearedMerge = status(cleared, .merge)
        XCTAssertEqual(clearedMerge.findingSummary, "Older head 72498e1: Dropped a test.")
        XCTAssertFalse(clearedMerge.detail.contains("Dropped a test"))

        let longWarning = """
        Review before merging: The AFTER patch makes two notable changes beyond the approved feature across multiple CLI test modules and wire schemas that should be checked carefully before merging.
        """
        XCTAssertGreaterThan(longWarning.count, MergeGateFindingPresentation.maxInlineSummaryChars)
        var sameHead = task()
        sameHead.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "e0049071234",
            decidedHeadSha: "72498e11234",
            detail: longWarning
        )
        sameHead.mergeBlockingState = .init(
            kind: MergeBlockingKind.resolvingConflict,
            badgeLabel: "Resolving",
            statusLine: "Resolving merge conflict",
            tooltip: "Boss is resolving a merge conflict on this pull request."
        )
        let sameHeadMerge = status(sameHead, .merge)
        XCTAssertEqual(sameHeadMerge.summary, "Merge: resolving conflicts")
        XCTAssertNotNil(sameHeadMerge.findingSummary)
        XCTAssertFalse(sameHeadMerge.findingSummary?.contains("Older head") == true)
        XCTAssertTrue(sameHeadMerge.findingSummary?.contains("The AFTER patch makes two notable changes") == true)
    }

    func testMergeBlockedMatchingHeadsDoesNotInventOlderHeadLabel() {
        let longFinding = """
        Review before merging: The AFTER patch makes two notable changes beyond the approved feature across multiple CLI test modules and wire schemas that should be checked carefully before merging.
        """
        var blocked = task()
        blocked.mergeIntent = .init(
            status: "needs_review",
            approvedHeadSha: "72498e11234",
            decidedHeadSha: "72498e11234",
            detail: longFinding
        )
        blocked.mergeBlockingState = .init(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: longFinding,
            tooltip: longFinding
        )
        let merge = status(blocked, .merge)
        XCTAssertEqual(merge.popoverTitle, "Merge blocked: review needed")
        XCTAssertFalse(merge.findingSummary?.contains("Older head") == true)
        XCTAssertNotNil(merge.findingSummary)
    }

    func testStripGatePrefixAgainQualifierAndSummaryCapBoundaries() {
        let qualified = "Review before merging again (older head 72498e1, current head a73b10d): Semantic conflict still needs a person."
        let parsed = MergeGateFindingPresentation.parse(rawText: qualified, isReviewGate: true)
        XCTAssertEqual(
            parsed.headline,
            "Merge blocked: review needed (older head 72498e1, current head a73b10d)"
        )
        XCTAssertEqual(parsed.summary, "Semantic conflict still needs a person.")

        let cap = MergeGateFindingPresentation.maxInlineSummaryChars
        let atCap = String(repeating: "a", count: cap)
        let (sentenceAtCap, remainderAtCap, truncatedAtCap) = MergeGateFindingPresentation.splitFirstSentence(atCap)
        XCTAssertEqual(sentenceAtCap, atCap)
        XCTAssertNil(remainderAtCap)
        XCTAssertFalse(truncatedAtCap)

        let under = String(repeating: "b", count: cap - 1)
        let (sentenceUnder, remainderUnder, truncatedUnder) = MergeGateFindingPresentation.splitFirstSentence(under)
        XCTAssertEqual(sentenceUnder, under)
        XCTAssertNil(remainderUnder)
        XCTAssertFalse(truncatedUnder)

        let over = String(repeating: "c", count: cap + 1)
        let (sentenceOver, _, truncatedOver) = MergeGateFindingPresentation.splitFirstSentence(over)
        XCTAssertTrue(truncatedOver)
        XCTAssertTrue(sentenceOver.hasSuffix("…"))
        XCTAssertLessThanOrEqual(sentenceOver.count, cap)

        let sentenceJustOver = String(repeating: "d", count: cap) + "."
        let (sentenceCapped, _, truncatedSentence) = MergeGateFindingPresentation.splitFirstSentence(sentenceJustOver)
        XCTAssertTrue(truncatedSentence)
        XCTAssertTrue(sentenceCapped.hasSuffix("…"))
        XCTAssertLessThanOrEqual(sentenceCapped.count, cap)
    }
    func testMergePausedByFindingsRevisionUsesInProgressAccentAndNextActorCopy() {
        var paused = task()
        paused.mergeIntent = .init(
            status: "invalidated",
            reason: "non_remediation_revision",
            detail: "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again."
        )
        paused.hasInProgressRevision = true
        paused.aiReviewState = "reviewed_with_findings"
        paused.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: 4 findings",
            systemImage: "exclamationmark.circle.fill",
            tooltip: "AI review found issues on the current PR head.",
            findingCount: 4,
            findingsRevisionTitle: "Fix review findings",
            findingsRevisionStatus: "running"
        )
        paused.mergeBlockingState = .init(
            kind: MergeBlockingKind.mergePaused,
            badgeLabel: "Merge paused",
            statusLine: "Merge request paused: the automatic review asked for changes after the merge was requested.",
            tooltip: "Merge request paused: the automatic review asked for changes after the merge was requested.\nNothing for you to do yet: Fix review findings is fixing 4 findings (running); it will be re-reviewed, then request the merge again.",
            nextActor: "boss",
            nextStep: "Nothing for you to do yet: Fix review findings is fixing 4 findings (running); it will be re-reviewed, then request the merge again.",
            popoverTitle: "Merge paused: fixing review findings"
        )

        let context = WorkCardSnapshotContext(column: .review, showsConflictClearedBadge: true)
        let merge = status(paused, .merge, context: context)
        XCTAssertEqual(merge.tone, .progress)
        XCTAssertEqual(merge.symbol, "clock")
        XCTAssertEqual(merge.popoverTitle, "Merge paused: fixing review findings")
        XCTAssertEqual(
            merge.findingSummary,
            "Merge request paused: the automatic review asked for changes after the merge was requested."
        )
        XCTAssertTrue(merge.findingDetails.isEmpty)
        XCTAssertEqual(
            merge.detail,
            "Nothing for you to do yet: Fix review findings is fixing 4 findings (running); it will be re-reviewed, then request the merge again.\nConflict cleared automatically.\nAI review: 4 findings, addressed by Fix review findings (running)"
        )
        XCTAssertFalse(merge.detail.contains("automatic revision flow"))
        XCTAssertFalse(merge.detail.contains("Review the result, then merge again."))
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testEndedBlockerToneIsRenderedFromEngine() {
        var ended = task()
        ended.mergeIntent = .init(status: "invalidated", reason: "blocked")
        for (engineTone, expectedTone) in [("attention", WorkCardStatus.Tone.attention), ("pending", .pending)] {
            ended.mergePopoverStatus = WorkMergePopoverStatus.parse([
                "request_merge": engineTone == "pending",
                "summary": "Merge: request again", "detail": "Engine explanation", "tone": engineTone
            ])
            let merge = status(ended, .merge)
            XCTAssertEqual(merge.tone, expectedTone)
            XCTAssertEqual(merge.summary, "Merge: request again")
            XCTAssertEqual(merge.detail, "Engine explanation")
            XCTAssertEqual(merge.linkTitle, "Open pull request")
            XCTAssertEqual(merge.requestMerge, engineTone == "pending")
        }
    }

    func testMergePopoverRedrawsWhenRequestActionBecomesUnavailable() {
        var ended = task()
        ended.mergePopoverStatus = WorkMergePopoverStatus(
            requestMerge: true, summary: "Merge: request again", detail: "Blocker resolved", tone: "pending"
        )
        let merge = status(ended, .merge)
        let available = WorkBoardCardStatusRow(statuses: [merge], onRequestMerge: {})
        let sending = WorkBoardCardStatusRow(statuses: [merge])
        XCTAssertNotEqual(available, sending)
    }

    func testEndedMergeRequestWithRunningReviewRevisionIsNotRed() {
        var paused = task()
        paused.mergeIntent = .init(
            status: "invalidated",
            reason: "non_remediation_revision",
            detail: "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again."
        )
        paused.hasInProgressRevision = true
        paused.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: request ended",
            "detail": "The merge request ended because the automatic review asked for changes.\nNothing for you to do yet: PR #4361 review: 2 finding(s) is running; it will be re-reviewed, then request the merge again.",
            "tone": "progress"
        ])
        let merge = status(paused, .merge)
        XCTAssertEqual(merge.tone, .progress)
        XCTAssertEqual(merge.summary, "Merge: request ended")
        XCTAssertTrue(merge.detail.contains("PR #4361 review: 2 finding(s)"))
        XCTAssertTrue(merge.detail.contains("Nothing for you to do yet"))
        XCTAssertFalse(merge.detail.contains("Your action"))
    }

    func testEndedMergeRequestWithoutRunningRevisionIsActionable() {
        var blocked = task()
        blocked.mergeIntent = .init(
            status: "invalidated",
            reason: "non_remediation_revision",
            detail: "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again."
        )
        blocked.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: request ended",
            "detail": "The merge request ended because the automatic review asked for changes.\nReview the updated pull request, then request the merge again.",
            "tone": "attention"
        ])
        let merge = status(blocked, .merge)
        XCTAssertEqual(merge.tone, .attention)
        XCTAssertEqual(merge.summary, "Merge: request ended")
        XCTAssertTrue(merge.detail.contains("request the merge again"))
    }

    func testConflictResolutionRevisionKeepsMergeInProgress() {
        var resolving = task()
        resolving.prMergeableState = "conflicting"
        resolving.mergeQueueState = "resolving_conflicts"
        resolving.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: resolving conflicts",
            "detail": "Boss is fixing the merge conflict.",
            "tone": "progress"
        ])
        let merge = status(resolving, .merge)
        XCTAssertEqual(merge.tone, .progress)
        XCTAssertEqual(merge.summary, "Merge: resolving conflicts")
    }

    func testMergeBlockedHumanActorKeepsRedGlyphAndYourActionLine() {
        var blocked = task()
        blocked.mergeIntent = .init(
            status: "invalidated",
            reason: "parked",
            detail: "Merge request ended: this item was parked. Merge again when it is ready."
        )
        blocked.aiReviewState = "reviewed_all_clear"
        blocked.mergeBlockingState = .init(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: "Merge request ended: this item was parked.",
            tooltip: "Merge request ended: this item was parked.\nYour action: unpark this item and merge again when it is ready.",
            nextActor: "human",
            nextStep: "Your action: unpark this item and merge again when it is ready.",
            popoverTitle: "Merge blocked"
        )

        let merge = status(blocked, .merge)
        XCTAssertEqual(merge.tone, .attention)
        XCTAssertEqual(merge.symbol, "nosign")
        XCTAssertEqual(merge.popoverTitle, "Merge blocked")
        XCTAssertEqual(merge.findingSummary, "Merge request ended: this item was parked.")
        XCTAssertTrue(merge.detail.hasPrefix("Your action: unpark this item and merge again when it is ready."))
        assertNoBodyLineRepeatsTitle(merge)
    }

    func testRejectedGrantClearsStartingAndAllowsAnotherAttempt() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-grant-ci-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }

        model.grantCiFixAttempt(workItemID: "task_grant")
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "grant_ci_fix_attempt")
        XCTAssertNil(sent[0]["note"])
        let pending = try XCTUnwrap(model.ciFailureBadges["task_grant"])
        XCTAssertTrue(pending.grantIsPending)
        XCTAssertNil(pending.grantError)
        let requestID = try XCTUnwrap(pending.grantRequestID)

        model.applyEventForTest(.workError(
            message: "a CI-fix revision is already queued or running for this pull request",
            requestId: requestID
        ))
        let failed = try XCTUnwrap(model.ciFailureBadges["task_grant"])
        XCTAssertFalse(failed.grantIsPending)
        XCTAssertEqual(
            failed.grantError,
            "a CI-fix revision is already queued or running for this pull request"
        )
        XCTAssertNil(model.workErrorMessage, "grant refusals stay inline on the CI popover")

        model.grantCiFixAttempt(workItemID: "task_grant")
        let retry = try XCTUnwrap(model.ciFailureBadges["task_grant"])
        XCTAssertTrue(retry.grantIsPending)
        XCTAssertEqual(sent.count, 2)
        XCTAssertNil(retry.grantError)
    }

    func testFailedGrantSendAllowsRetry() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-grant-ci-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = false
        model.grantCiFixAttempt(workItemID: "task_grant")
        let failed = try XCTUnwrap(model.ciFailureBadges["task_grant"])
        XCTAssertFalse(failed.grantIsPending)
        XCTAssertEqual(failed.grantError, "Could not send the extra CI-fix attempt. Reconnect and try again.")

        model.engine.simulateConnectedForTesting = true
        model.grantCiFixAttempt(workItemID: "task_grant")
        XCTAssertTrue(try XCTUnwrap(model.ciFailureBadges["task_grant"]).grantIsPending)
    }

    func testStatusPopoverStateTracksGrantPendingAndError() {
        var task = task()
        task.ciRequiredState = "fail"
        task.blockedReason = "ci_failure_exhausted"
        var pendingBadge = CiFailureBadge(state: .exhausted, attemptsUsed: 3, budget: 3)
        pendingBadge.grantRequestID = "req"
        let pending = status(task, .ci, context: .init(column: .review, ciFailureBadge: pendingBadge))
        XCTAssertTrue(pending.grantCiFixPending)
        XCTAssertNil(pending.grantCiFixError)

        var failedBadge = CiFailureBadge(state: .exhausted, attemptsUsed: 3, budget: 3)
        failedBadge.grantError = "already queued or running"
        let failed = status(task, .ci, context: .init(column: .review, ciFailureBadge: failedBadge))
        XCTAssertFalse(failed.grantCiFixPending)
        XCTAssertEqual(failed.grantCiFixError, "already queued or running")
    }

    func testStartReviewButtonAppearsOnlyWhenExplicitReviewStartIsNeeded() {
        var cycleLimit = task()
        cycleLimit.aiReviewState = "review_not_required"
        cycleLimit.aiReviewBadge = .init(
            label: "AI review: cycle limit reached",
            systemImage: "exclamationmark.circle",
            tooltip: "Automatic review stopped at the cycle limit. This head is not cleared by AI review. Start a review explicitly to review this head; no automatic review is queued.\nLast reviewed 1a2b3c4 on 2026-12-09 18:00 UTC: 2 findings.",
            skipGateOutcome: "skipped_cycle_cap"
        )
        let cycleStatus = status(cycleLimit, .aiReview, context: .init(column: .review))
        XCTAssertEqual(cycleStatus.startAIReviewTarget, .init(workItemID: cycleLimit.id, prNumber: 42, repo: "example/repo"))
        XCTAssertEqual(cycleStatus.tone, .pending, "unreviewed head at the cycle limit uses the warning tone")
        XCTAssertTrue(cycleStatus.detail.contains("Automatic review stopped at the cycle limit. The current head has not been reviewed. Start a review to review it."))
        XCTAssertTrue(cycleStatus.detail.contains("Last reviewed 1a2b3c4"))
        XCTAssertFalse(cycleStatus.detail.contains("not cleared by AI review"))
        XCTAssertFalse(cycleStatus.detail.contains("no automatic review is queued"))

        var notReviewedCycleLimit = cycleLimit
        notReviewedCycleLimit.aiReviewState = "not_reviewed"
        let notReviewedStatus = status(notReviewedCycleLimit, .aiReview, context: .init(column: .review))
        XCTAssertNotNil(notReviewedStatus.startAIReviewTarget)
        XCTAssertEqual(notReviewedStatus.tone, .pending)

        var queued = cycleLimit
        queued.aiReviewState = "review_queued"
        XCTAssertNil(status(queued, .aiReview, context: .init(column: .review)).startAIReviewTarget)
        XCTAssertNotEqual(status(queued, .aiReview, context: .init(column: .review)).tone, .pending)

        var reviewing = cycleLimit
        reviewing.aiReviewing = true
        XCTAssertNil(status(reviewing, .aiReview, context: .init(column: .review)).startAIReviewTarget)
        XCTAssertNotEqual(status(reviewing, .aiReview, context: .init(column: .review)).tone, .pending)

        var clean = task()
        clean.aiReviewState = "reviewed_all_clear"
        XCTAssertNil(status(clean, .aiReview, context: .init(column: .review)).startAIReviewTarget)
        XCTAssertEqual(status(clean, .aiReview, context: .init(column: .review)).tone, .good)

        var closed = cycleLimit
        closed.status = "cancelled"
        XCTAssertNil(status(closed, .aiReview, context: .init(column: .review)).startAIReviewTarget)
        XCTAssertNotEqual(status(closed, .aiReview, context: .init(column: .review)).tone, .pending)

        let optimisticQueued = status(
            cycleLimit, .aiReview,
            context: .init(column: .review, aiReviewStartQueued: true)
        )
        XCTAssertNil(optimisticQueued.startAIReviewTarget)
        XCTAssertEqual(optimisticQueued.summary, "AI review: queued")
        XCTAssertEqual(optimisticQueued.tone, .progress)
    }

    func testStartAIReviewViewModelPreventsDoubleFireAndFormatsErrors() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-start-review-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }

        let target = WorkCardStatus.StartAIReviewTarget(workItemID: "task_cycle", prNumber: 4483, repo: "spinyfin/mono")
        model.startAIReview(target: target)
        model.startAIReview(target: target) // double-fire while in flight is ignored
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "trigger_pr_review")
        XCTAssertEqual(sent[0]["pr_number"] as? Int, 4483)
        XCTAssertEqual(sent[0]["repo"] as? String, "spinyfin/mono")
        let requestID = try XCTUnwrap(model.aiReviewStartInFlightByTaskID["task_cycle"])

        model.applyEventForTest(.workError(
            message: "cannot start review batch: PR is CLOSED",
            requestId: requestID
        ))
        XCTAssertNil(model.aiReviewStartInFlightByTaskID["task_cycle"])
        XCTAssertNil(model.workErrorMessage, "start-review errors stay inline in the AI review popover")
        XCTAssertEqual(
            model.aiReviewStartErrorByTaskID["task_cycle"],
            "Could not start review: this pull request is closed. Reopen the pull request if you still want it reviewed."
        )

        model.startAIReview(target: target)
        XCTAssertEqual(sent.count, 2)
        XCTAssertNil(model.aiReviewStartErrorByTaskID["task_cycle"])
        let retryRequestID = try XCTUnwrap(model.aiReviewStartInFlightByTaskID["task_cycle"])
        model.applyEventForTest(.prReviewTriggered(
            workItemId: "task_cycle",
            prUrl: "https://github.com/spinyfin/mono/pull/4483",
            alreadyActive: false,
            requestId: retryRequestID
        ))
        XCTAssertNil(model.aiReviewStartInFlightByTaskID["task_cycle"])
        XCTAssertTrue(model.aiReviewStartQueuedTaskIDs.contains("task_cycle"))

        // Admitted (observed active), then stopped at the cycle limit: the
        // optimistic marker retires so Start review reappears.
        var snapshot = task(id: "task_cycle")
        snapshot.aiReviewState = "review_queued"
        model.clearQueuedStartAIReviewIfUpdated(snapshot)
        XCTAssertTrue(model.aiReviewStartQueuedTaskIDs.contains("task_cycle"))
        snapshot.aiReviewState = "review_not_required"
        model.clearQueuedStartAIReviewIfUpdated(snapshot)
        XCTAssertFalse(model.aiReviewStartQueuedTaskIDs.contains("task_cycle"))

        // Never observed active: bounded by the TTL.
        model.aiReviewStartQueuedTaskIDs.insert("task_cycle")
        model.aiReviewStartQueuedAt["task_cycle"] = Date()
        model.clearQueuedStartAIReviewIfUpdated(snapshot)
        XCTAssertTrue(model.aiReviewStartQueuedTaskIDs.contains("task_cycle"))
        model.clearQueuedStartAIReviewIfUpdated(
            snapshot, now: Date().addingTimeInterval(ChatViewModel.queuedStartAIReviewTTL + 1))
        XCTAssertFalse(model.aiReviewStartQueuedTaskIDs.contains("task_cycle"))
    }

    func testWorkFileCountAllowanceParseAndMergeGateDetail() {
        let parsed = WorkFileCountAllowance.parse([
            "files": 33,
            "limit": 30,
            "execution_id": "exec_abc",
            "recorded_at": "2026-12-06T17:30:00Z",
            "summary": "33 / 30 files: within small-overage allowance",
        ])
        XCTAssertEqual(
            parsed,
            WorkFileCountAllowance(
                files: 33,
                limit: 30,
                executionId: "exec_abc",
                recordedAt: "2026-12-06T17:30:00Z",
                summary: "33 / 30 files: within small-overage allowance"
            )
        )
        XCTAssertNil(WorkFileCountAllowance.parse(nil))
        XCTAssertNil(WorkFileCountAllowance.parse(["files": 33, "limit": 30]))
        XCTAssertNil(
            WorkFileCountAllowance.parse([
                "files": 33,
                "limit": 30,
                "execution_id": "exec_abc",
                "recorded_at": "2026-12-06T17:30:00Z",
                "summary": "",
            ])
        )

        var item = task()
        item.fileCountAllowance = parsed
        let merge = status(item, .merge)
        XCTAssertTrue(
            merge.detail.contains("33 / 30 files: within small-overage allowance"),
            "Expected merge detail to include file-count allowance summary, got: \(merge.detail)"
        )
        XCTAssertTrue(
            WorkNavigatorReview.gateExplanation(item).contains("33 / 30 files: within small-overage allowance")
        )
    }

    func testEngineMergeStatusIncludesFileCountAllowance() {
        var card = task()
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: no conflicts",
            "detail": "Ready for review.",
            "tone": "good",
        ])
        card.fileCountAllowance = WorkFileCountAllowance(
            files: 33,
            limit: 30,
            executionId: "exec_abc",
            recordedAt: "2026-12-06T17:30:00Z",
            summary: "33 / 30 files: within small-overage allowance"
        )
        let merge = status(card, .merge)
        XCTAssertEqual(
            merge.detail,
            "Ready for review.\n33 / 30 files: within small-overage allowance"
        )
    }

    func testCIClickRefreshesPRChecksAndAppliesRuntimePatchInline() throws {
        let model = ChatViewModel(socketPath: "/tmp/pr-recheck-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.products = [WorkProduct(id: "product", name: "Mono", slug: "mono", description: "",
            repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")]
        model.selectedWorkProductID = "product"
        var stale = WorkTask(id: "card-pr", productID: "product", projectID: nil, kind: "chore",
            name: "PR card", description: "", status: "in_review", priority: "medium", ordinal: 1,
            prURL: "https://github.com/spinyfin/mono/pull/4181", deletedAt: nil, createdAt: "", updatedAt: "")
        stale.ciRequiredState = "fail"
        stale.prMergeableState = "conflicting"
        stale.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.queueRejectedCi,
            badgeLabel: "Queue rejected: CI",
            statusLine: "Merge queue rejected due to failing checks",
            tooltip: "The merge queue evicted this pull request because required checks failed."
        )
        let runtime = WorkTaskRuntime(workItemID: stale.id, executionStatus: nil,
            runStatus: nil, executionID: nil, dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
        model.choresByProductID = ["product": [stale]]
        model.taskRuntimesByID = [stale.id: runtime]
        let row = WorkCardRenderState(model: model, id: stale.id, column: .review, style: .classic)
        model.presentationUpdates.flush()

        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }

        let initialCI = try XCTUnwrap(row.value?.snapshot.statuses.first { $0.id == .ci })
        XCTAssertEqual(initialCI.tone, .pending)
        let requestID = try XCTUnwrap(model.recheckWorker(initialCI))
        model.presentationUpdates.flush()

        let checkingCI = try XCTUnwrap(row.value?.snapshot.statuses.first { $0.id == .ci })
        XCTAssertEqual(checkingCI.prCheck, .checking)
        XCTAssertEqual(requests.last?["type"] as? String, "recheck_pr_checks")
        XCTAssertEqual(requests.last?["work_item_id"] as? String, stale.id)
        XCTAssertNil(model.recheckWorker(checkingCI), "duplicate clicks coalesce while refresh is in flight")

        var refreshed = stale
        refreshed.ciRequiredState = "success"
        refreshed.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.conflict,
            badgeLabel: "Conflict",
            statusLine: "Pull request has merge conflicts",
            tooltip: "This pull request has merge conflicts with its base branch."
        )
        model.applyEventForTest(.workRuntimePatch(
            productId: "product",
            cards: [WorkRuntimePatchCard(item: .chore(refreshed), runtime: runtime)],
            absent: [],
            isComplete: true,
            requestId: requestID,
            revision: 2
        ))
        model.presentationUpdates.flush()

        let greenCI = try XCTUnwrap(row.value?.snapshot.statuses.first { $0.id == .ci })
        let conflictMerge = try XCTUnwrap(row.value?.snapshot.statuses.first { $0.id == .merge })
        XCTAssertNil(greenCI.prCheck)
        XCTAssertEqual(greenCI.tone, .good)
        XCTAssertEqual(greenCI.summary, "CI: all required checks passed")
        XCTAssertEqual(conflictMerge.tone, .attention)
        XCTAssertEqual(conflictMerge.summary, "Merge: conflict needs attention")

        let failingID = try XCTUnwrap(model.recheckWorker(greenCI))
        model.applyEventForTest(.workError(message: "Could not refresh checks: rate limit", requestId: failingID))
        model.presentationUpdates.flush()
        let failedRefreshCI = try XCTUnwrap(row.value?.snapshot.statuses.first { $0.id == .ci })
        XCTAssertEqual(failedRefreshCI.prCheck, .failed("Could not refresh checks: rate limit"))
        XCTAssertEqual(failedRefreshCI.tone, .good, "refresh transport failure keeps last known check state")
        XCTAssertNil(model.workErrorMessage, "refresh failures render inline in the popover, never as a modal")
    }
}
