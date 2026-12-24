import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Trunk merge-queue design doc, task 8: the `action` value on a
/// `merge_when_ready_accepted` reply (`MergeAction::as_str()` on the
/// engine) drives an inline confirmation banner on the originating card
/// (`ChatViewModel.mergeFeedbackNotice`), with `"trunk_enqueued"` getting
/// its own "This PR was added to the merge queue." copy and
/// `"trunk_already_enqueued"` getting "This PR is already in the merge queue." so a
/// duplicate click is not presented as a fresh submission.
@MainActor
final class MergeWhenReadyFeedbackTests: XCTestCase {
    func testMergeStatusesArePlainLanguageAndNeverWarnings() {
        let model = makeModel()
        let cases = [
            ("resolving_conflicts", "Boss is resolving conflicts and will merge this PR afterwards."),
            ("merge_request_recorded", "The merge request for this PR is already recorded."),
            ("merge_in_progress", "Boss is already preparing this PR to merge."),
            ("rebase_waiting_for_checks", "This PR has been updated and is waiting for checks."),
            ("trunk_already_enqueued", "This PR is already in the merge queue."),
            ("trunk_enqueued", "This PR was added to the merge queue."),
            ("already_merged", "This PR is already merged."),
            ("rebasing_onto_base", "Boss is updating this PR before merging."),
            ("merge_requested", "The merge request for this PR was accepted.")
        ]
        for (action, expected) in cases {
            model.mergeRequestIDsByTaskID["card"] = "feedback-request"
            model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: "card", requestID: model.mergeRequestIDsByTaskID["card"], prURL: "u", action: action))
            XCTAssertEqual(model.mergeFeedbackNotice?.message, expected)
            XCTAssertNil(model.workErrorMessage)
            XCTAssertNil(model.mergeErrorNoticesByTaskID["card"])
            for token in ["merge_when_ready:", "last_trunk_state=", "boss:", "https://"] {
                XCTAssertFalse(expected.contains(token))
            }
        }
    }

    func testProgressInvalidatesBothCardAndBadgeStrip() {
        let snapshot = WorkCardSnapshot.build(task: makeMergeTask(id: "progress"), context: WorkCardSnapshotContext(column: .review))
        XCTAssertNotEqual(
            WorkBoardCardView(snapshot: snapshot),
            WorkBoardCardView(snapshot: snapshot, isRequestingMerge: true)
        )
        let slice = WorkBoardCardBadgeStripSlice(snapshot: snapshot)
        XCTAssertNotEqual(
            WorkBoardCardFooterActions(slice: slice),
            WorkBoardCardFooterActions(slice: slice, isRequestingMerge: true)
        )
    }

    func testClickPublishesProgressImmediatelyAndDoesNotSendTwice() {
        let model = makeModel()
        let task = makeMergeTask(id: "merge_progress")
        model.engine.simulateConnectedForTesting = true
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        var published = false
        let subscription = model.$mergingWhenReadyIDs.sink { published = $0.contains(task.id) }
        model.mergeWhenReady(for: task)
        XCTAssertTrue(published)
        XCTAssertNil(model.mergeFeedbackNotice)
        model.mergeWhenReady(for: task)
        XCTAssertEqual(sends, 1)
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], prURL: "u", action: "merge_requested"))
        XCTAssertFalse(published)
        XCTAssertEqual(model.mergeFeedbackNotice?.message, "The merge request for this PR was accepted.")
        withExtendedLifetime(subscription) {}
    }

    func testTimeoutRestoresControlAndOldTimeoutCannotExpireRetry() {
        let model = makeModel()
        let task = makeMergeTask(id: "merge_timeout")
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task)
        let first = model.mergeRequestStartedAt[task.id]!
        model.expireMergeRequest(for: task.id, startedAt: first)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertEqual(model.mergeErrorNoticesByTaskID[task.id], "This PR’s merge request timed out; check the PR on GitHub before trying again.")
        model.mergeWhenReady(for: task)
        model.expireMergeRequest(for: task.id, startedAt: first)
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
        model.applyEventForTest(.workError(message: "rejected", requestId: nil))
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertEqual(model.mergeErrorNoticesByTaskID[task.id], "rejected")
    }

    func testConfirmationWaitDoesNotTimeOutAndDisconnectedConfirmRestoresControl() throws {
        let model = makeModel()
        let task = makeMergeTask(id: "merge_confirmation")
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task)
        let started = model.mergeRequestStartedAt[task.id]!
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")])
        model.expireMergeRequest(for: task.id, startedAt: started)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id], "waiting on the modal is not a merge error")
        XCTAssertNotNil(model.pendingMergeRevisionConfirmation)
        model.engine.simulateConnectedForTesting = false
        model.confirmMergeRevision(workItemID: task.id, confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertEqual(
            model.mergeErrorNoticesByTaskID[task.id],
            "This PR’s merge request could not be sent; reconnect to Boss and try again."
        )
    }

    func testDisconnectReplacesProgressWithAnErrorImmediately() {
        let model = makeModel()
        let task = makeMergeTask(id: "merge_disconnect")
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task)
        model.applyEventForTest(.disconnected)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNotNil(model.mergeErrorNoticesByTaskID[task.id])
        XCTAssertNil(model.mergeRequestStartedAt[task.id])
    }

    func testConfirmationAfterReconnectRestoresTheDuplicateGuard() throws {
        let model = makeModel()
        let task = makeMergeTask(id: "merge_reconnect")
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task, origin: .reviewGuideViewer)
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")])
        let oldConfirmationID = try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id)
        model.engine.simulateConnectedForTesting = false
        model.applyEventForTest(.disconnected)
        model.engine.simulateConnectedForTesting = true
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        model.confirmMergeRevision(workItemID: task.id, confirmationID: oldConfirmationID)
        model.mergeWhenReady(for: task)
        XCTAssertEqual(sends, 1)
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNotNil(model.mergeRequestStartedAt[task.id])
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
        XCTAssertEqual(model.mergeRevisionConfirmationOrigins[task.id], .board)
        XCTAssertNil(model.pendingMergeRevisionConfirmation, "a reconnect invalidates old consent")
    }

    func testHandleMergeConfirmationDoesNotPopulateErrorBanner() {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let task = makeMergeTask(id: "merge_confirmation_banner")
        model.mergeWhenReady(for: task)
        model.mergeErrorNoticesByTaskID[task.id] = "Resolve the PR conflicts before merging again."
        model.handleMergeConfirmation(
            workItemID: task.id,
            requestID: model.mergeRequestIDsByTaskID[task.id],
            revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")]
        )
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, task.id)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
    }

    func testRepeatAttemptWhileConfirmationPendingDoesNotPopulateErrorBanner() async {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let task = makeMergeTask(id: "merge_repeat_banner")
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        model.mergeWhenReady(for: task)
        model.handleMergeConfirmation(
            workItemID: task.id,
            requestID: model.mergeRequestIDsByTaskID[task.id],
            revisions: [OpenMergeRevision(id: "r", label: "revision", status: "open")]
        )
        model.mergeErrorNoticesByTaskID[task.id] = "stale confirmation hint"
        model.mergeWhenReady(for: task)
        XCTAssertEqual(sends, 1)
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
        await waitForMainQueueTurn()
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, task.id)
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
    }

    func testQueuedConfirmationDoesNotPopulateErrorBanner() throws {
        let model = makeModel()
        let first = [OpenMergeRevision(id: "r1", label: "one", status: "open")]
        let second = [OpenMergeRevision(id: "r2", label: "two", status: "blocked")]
        model.mergingWhenReadyIDs = ["task_a", "task_b"]
        model.mergeRequestIDsByTaskID = Dictionary(uniqueKeysWithValues: ["task_a", "task_b"].map { ($0, "request-" + $0) })
        model.mergeErrorNoticesByTaskID["task_b"] = "stale error"

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: first))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_b", requestID: model.mergeRequestIDsByTaskID["task_b"], revisions: second))

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "task_a")
        XCTAssertEqual(model.queuedMergeRevisionConfirmations.map(\.workItemID), ["task_b"])
        XCTAssertNil(model.mergeErrorNoticesByTaskID["task_a"])
        XCTAssertNil(model.mergeErrorNoticesByTaskID["task_b"])

        model.cancelMergeRevisionConfirmation(workItemID: "task_a", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertNil(model.mergeErrorNoticesByTaskID["task_a"])
        XCTAssertNil(model.mergeErrorNoticesByTaskID["task_b"])
    }

    func testConfirmAndCancelPreserveConsentWithoutConfirmationBanner() throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let revisions = [OpenMergeRevision(id: "r", label: "revision", status: "open")]
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        let task = makeMergeTask(id: "merge_consent")
        model.mergeWhenReady(for: task)
        XCTAssertEqual(requests.count, 1)
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: revisions)
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])

        model.cancelMergeRevisionConfirmation(workItemID: task.id, confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertNil(model.pendingMergeRevisionConfirmation)
        XCTAssertEqual(requests.count, 1, "cancel must not send another merge request")
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])

        model.mergeWhenReady(for: task)
        XCTAssertEqual(requests.count, 2)
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: revisions)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertNil(model.pendingMergeRevisionConfirmation)
        XCTAssertEqual(requests.count, 3)
        XCTAssertEqual(requests.last?["type"] as? String, "merge_when_ready")
        XCTAssertEqual(requests.last?["confirmed_revisions"] as? [[String: String]], revisions.map(\.wirePayload))
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
    }

    func testTrunkEnqueuedSetsDistinctFeedbackText() {
        let model = makeModel()
        model.mergingWhenReadyIDs.insert("task_1")
        model.mergeRequestIDsByTaskID["task_1"] = "request-" + "task_1"

        model.mergeRequestIDsByTaskID["task_1"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(
            workItemID: "task_1", requestID: model.mergeRequestIDsByTaskID["task_1"],
            prURL: "https://github.com/x/y/pull/1",
            action: "trunk_enqueued"
        ))

        XCTAssertEqual(model.mergeFeedbackNotice?.taskID, "task_1")
        XCTAssertEqual(model.mergeFeedbackNotice?.message, "This PR was added to the merge queue.")
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_1"), "in-flight guard must clear on any accepted action")
    }

    func testTrunkAlreadyEnqueuedSetsDistinctFeedbackText() {
        let model = makeModel()
        model.mergingWhenReadyIDs.insert("task_1")
        model.mergeRequestIDsByTaskID["task_1"] = "request-" + "task_1"

        model.mergeRequestIDsByTaskID["task_1"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(
            workItemID: "task_1", requestID: model.mergeRequestIDsByTaskID["task_1"],
            prURL: "https://github.com/x/y/pull/1",
            action: "trunk_already_enqueued"
        ))

        XCTAssertEqual(model.mergeFeedbackNotice?.message, "This PR is already in the merge queue.")
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_1"), "in-flight guard must clear on any accepted action")
    }

    func testGitHubMergeRequestGetsFeedbackText() {
        let model = makeModel()

        model.mergeRequestIDsByTaskID["t"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: "t", requestID: model.mergeRequestIDsByTaskID["t"], prURL: "u", action: "merge_requested"))
        XCTAssertEqual(model.mergeFeedbackNotice?.message, "The merge request for this PR was accepted.")
    }

    func testUnrecognisedActionFallsBackRatherThanCrashing() {
        let model = makeModel()
        model.mergeRequestIDsByTaskID["t"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: "t", requestID: model.mergeRequestIDsByTaskID["t"], prURL: "u", action: "some_future_action"))
        XCTAssertEqual(model.mergeFeedbackNotice?.message, "The merge request for this PR was accepted.")
    }

    func testClearMergeFeedbackDismissesNotice() {
        let model = makeModel()
        model.mergeRequestIDsByTaskID["task_1"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: "task_1", requestID: model.mergeRequestIDsByTaskID["task_1"], prURL: "u", action: "trunk_enqueued"))
        XCTAssertNotNil(model.mergeFeedbackNotice)

        model.clearMergeFeedback()
        XCTAssertNil(model.mergeFeedbackNotice)
    }

    func testSecondAcceptedActionReplacesThePreviousNotice() {
        let model = makeModel()
        model.mergeRequestIDsByTaskID["task_1"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: "task_1", requestID: model.mergeRequestIDsByTaskID["task_1"], prURL: "u", action: "trunk_enqueued"))
        model.mergeRequestIDsByTaskID["task_2"] = "feedback-request"
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: "task_2", requestID: model.mergeRequestIDsByTaskID["task_2"], prURL: "u", action: "merge_requested"))

        XCTAssertEqual(model.mergeFeedbackNotice?.taskID, "task_2")
        XCTAssertEqual(model.mergeFeedbackNotice?.message, "The merge request for this PR was accepted.")
    }

    /// A failed merge, then a retry that is accepted, must leave the error
    /// map empty — otherwise dismissing the success banner resurrects the
    /// stale failure for the rest of the session.
    func testFailRetryAcceptClearsMergeErrorNotice() {
        let model = makeModel()
        var task = WorkTask(
            id: "task_1",
            productID: "prod_test",
            projectID: nil,
            kind: "task",
            name: "Merge me",
            description: "",
            status: "in_review",
            priority: "medium",
            ordinal: nil,
            prURL: "https://github.com/x/y/pull/1",
            deletedAt: nil,
            createdAt: "2026-05-14T00:00:00Z",
            updatedAt: "2026-05-14T00:00:00Z"
        )
        task.mergeQueueState = nil
        model.taskIndexByID = [task.id: task]

        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task)
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))

        model.applyEventForTest(.workError(message: "merge failed", requestId: nil))
        XCTAssertEqual(model.mergeErrorNoticesByTaskID[task.id], "merge failed")
        XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty)

        model.mergeWhenReady(for: task)
        XCTAssertNil(
            model.mergeErrorNoticesByTaskID[task.id],
            "a fresh attempt must clear the stale error immediately"
        )

        model.applyEventForTest(.mergeWhenReadyAccepted(
            workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id],
            prURL: "https://github.com/x/y/pull/1",
            action: "trunk_enqueued"
        ))
        XCTAssertTrue(model.mergeErrorNoticesByTaskID.isEmpty)
        XCTAssertEqual(model.mergeFeedbackNotice?.taskID, task.id)

        model.clearMergeFeedback()
        XCTAssertTrue(
            model.mergeErrorNoticesByTaskID.isEmpty,
            "dismissing the success banner must not resurrect the failure"
        )
    }

    // MARK: - Shared control (card + review-guide viewer)

    /// The extracted `MergeWhenReadyControl` (design: "Extract the current
    /// card merge control and confirmation into one reusable
    /// presentation/action component, used by both card and viewer") hosts
    /// and lays out on its own, independent of a `WorkCardSnapshot`. The
    /// card and the review-guide viewer header both mount it with only an
    /// `onConfirm` closure that calls `mergeWhenReady(for:)` — this test
    /// pins that the shared view itself renders without needing snapshot
    /// or task context.
    @MainActor
    func testMergeWhenReadyControlHostsAndRenders() {
        let view = MergeWhenReadyControl(onConfirm: {})
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 60, height: 30)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.width, 0)
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    /// The control carries the work item and surface it logs under, and still
    /// renders when it is given them.
    @MainActor
    func testMergeWhenReadyControlWithDiagnosticsIdentityHostsAndRenders() {
        let view = MergeWhenReadyControl(workItemID: "item-1", surface: "board_card", onConfirm: {})
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 60, height: 30)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.width, 0)
    }

    func testMergeWhenReadyConsentMessageIncludesDesignPlanDisclosures() {
        XCTAssertEqual(MergeWhenReadyConsent.message(for: nil), MergeWhenReadyConsent.message)

        let pending = WorkDesignPlanSignoff(
            state: .pendingMerge,
            proposalId: "prop-1",
            reviewedPrUrl: "https://github.com/x/y/pull/1",
            reviewedPrHeadSha: "abc1234def5678",
            inScopeEntryCount: 3,
            estimatedChangedFiles: 12,
            estimatedChangedLines: 450,
            sizeSignoffRequired: true,
            sizeNote: "Touches three crates.",
            sizeSummary: "3 implementation tasks (~12 files, ~450 lines)",
            scopeDecisions: ["Decision S1: Keep flag experimental.", "Decision S2: Reuse existing table."],
            approvalStatement: "Choosing Merge approves this 3-task plan for commit abc1234.",
            blocksMerge: false
        )
        let msg = MergeWhenReadyConsent.message(for: pending)
        XCTAssertTrue(msg.contains("Choosing Merge approves this 3-task plan for commit abc1234."))
        XCTAssertTrue(msg.contains("Plan size: 3 implementation tasks (~12 files, ~450 lines)"))
        XCTAssertTrue(msg.contains("Touches three crates."))
        XCTAssertTrue(msg.contains("1. Decision S1: Keep flag experimental."))
        XCTAssertTrue(msg.contains("2. Decision S2: Reuse existing table."))
        XCTAssertTrue(msg.contains(MergeWhenReadyConsent.message))

        var approved = pending
        approved.state = .approved
        XCTAssertEqual(MergeWhenReadyConsent.message(for: approved), MergeWhenReadyConsent.message)
    }

    func testBoardCardAndFooterInvalidateWhenDesignPlanSignoffChanges() {
        let task = makeMergeTask(id: "design_card")
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        let slice = WorkBoardCardBadgeStripSlice(snapshot: snapshot)
        let signoffA = WorkDesignPlanSignoff(
            state: .pendingMerge,
            proposalId: "prop-a",
            reviewedPrUrl: "https://github.com/x/y/pull/1",
            reviewedPrHeadSha: "1111111",
            inScopeEntryCount: 2,
            estimatedChangedFiles: 8,
            estimatedChangedLines: 200,
            sizeSignoffRequired: true,
            sizeSummary: "2 implementation tasks (~8 files, ~200 lines)",
            scopeDecisions: ["S1"],
            approvalStatement: "Approves plan A.",
            blocksMerge: false
        )
        var signoffB = signoffA
        signoffB.proposalId = "prop-b"
        signoffB.reviewedPrHeadSha = "2222222"

        XCTAssertNotEqual(
            WorkBoardCardView(snapshot: snapshot, designPlanSignoff: signoffA),
            WorkBoardCardView(snapshot: snapshot, designPlanSignoff: signoffB)
        )
        XCTAssertNotEqual(
            WorkBoardCardFooterActions(slice: slice, designPlanSignoff: signoffA),
            WorkBoardCardFooterActions(slice: slice, designPlanSignoff: signoffB)
        )
    }

    func testMergeWhenReadyUsesCapturedDesignPlanConsentOverReplacedTaskPlan() throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }

        let captured = WorkDesignPlanSignoff(
            state: .pendingMerge,
            proposalId: "prop-reviewed",
            reviewedPrUrl: "https://github.com/x/y/pull/1",
            reviewedPrHeadSha: "aaaaaaa",
            inScopeEntryCount: 2,
            estimatedChangedFiles: 6,
            estimatedChangedLines: 150,
            sizeSignoffRequired: true,
            sizeSummary: "2 implementation tasks (~6 files, ~150 lines)",
            scopeDecisions: ["S1"],
            approvalStatement: "Approves reviewed plan.",
            blocksMerge: false
        )
        var replaced = captured
        replaced.proposalId = "prop-replaced"
        replaced.reviewedPrHeadSha = "bbbbbbb"

        var task = makeMergeTask(id: "design_capture")
        task.designPlanSignoff = replaced
        model.taskIndexByID = [task.id: task]

        model.mergeWhenReady(for: task, origin: .board, consent: .captured(captured))
        XCTAssertEqual(requests.count, 1)
        let firstConsent = try XCTUnwrap(requests[0]["design_plan_consent"] as? [String: String])
        XCTAssertEqual(firstConsent["proposal_id"], "prop-reviewed")
        XCTAssertEqual(firstConsent["reviewed_head_sha"], "aaaaaaa")

        // The captured consent must also survive open-revision confirmation.
        model.handleMergeConfirmation(
            workItemID: task.id,
            requestID: model.mergeRequestIDsByTaskID[task.id],
            revisions: [OpenMergeRevision(id: "rev-1", label: "rev", status: "open")]
        )
        model.confirmMergeRevision(
            workItemID: task.id,
            confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id)
        )
        XCTAssertEqual(requests.count, 2)
        let secondConsent = try XCTUnwrap(requests[1]["design_plan_consent"] as? [String: String])
        XCTAssertEqual(secondConsent["proposal_id"], "prop-reviewed")
        XCTAssertEqual(secondConsent["reviewed_head_sha"], "aaaaaaa")
    }

    func testPrecededMergeHandlersKeepSignoffAndConsentAndPopoverShowsPlan() {
        var dismissed = 0
        var received: WorkDesignPlanSignoff?
        let signoff = pendingDesignPlanSignoff(proposalId: "prop-popover")
        let handlers = WorkMergeActionHandlers(
            workItemID: "design_popover",
            requestMerge: {},
            requestMergeWithConsent: { received = $0 },
            designPlanSignoff: signoff
        ).preceded(by: { dismissed += 1 })

        XCTAssertEqual(handlers.designPlanSignoff, signoff)
        XCTAssertNotNil(handlers.requestMergeWithConsent)
        handlers.requestMergeWithConsent?(signoff)
        XCTAssertEqual(dismissed, 1)
        XCTAssertEqual(received, signoff)

        var card = makeMergeTask(id: "design_popover")
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: no conflicts",
            "detail": "Request the merge when you are ready.",
            "tone": "good", "next_actor": "human", "next_step": "Waiting on you.",
            "action": "request_merge",
        ])
        let merge = WorkCardSnapshot.build(
            task: card, context: WorkCardSnapshotContext(column: .review)
        ).statuses.first { $0.id == .merge }!
        func height(_ handlers: WorkMergeActionHandlers) -> CGFloat {
            let host = NSHostingView(rootView: WorkCardStatusPopoverContent(
                status: merge, mergeActions: handlers, confirmingMergeRequest: true
            ))
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            host.layoutSubtreeIfNeeded()
            return host.fittingSize.height
        }
        let withoutPlan = WorkMergeActionHandlers(requestMerge: {}).preceded(by: {})
        XCTAssertGreaterThan(height(handlers), height(withoutPlan))
        XCTAssertTrue(
            MergeWhenReadyConsent.message(for: handlers.designPlanSignoff)
                .contains("1. Decision S1: Keep flag experimental.")
        )
    }

    func testRepairReviewMergeSendsCapturedDesignPlanConsent() throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }

        let captured = pendingDesignPlanSignoff(proposalId: "prop-repair")
        var replaced = captured
        replaced.proposalId = "prop-repair-replaced"
        replaced.reviewedPrHeadSha = "bbbbbbb"

        var task = makeMergeTask(id: "repair_design")
        task.designPlanSignoff = captured
        model.choresByProductID = [task.productID: [task]]
        let actions = model.repairReviewActions(for: task)
        XCTAssertEqual(actions.designPlanSignoff, captured)
        XCTAssertNotNil(actions.mergeWithConsent)

        task.designPlanSignoff = replaced
        model.choresByProductID = [task.productID: [task]]
        actions.mergeWithConsent?(captured)

        XCTAssertEqual(requests.count, 1)
        let consent = try XCTUnwrap(requests[0]["design_plan_consent"] as? [String: String])
        XCTAssertEqual(consent["proposal_id"], "prop-repair")
        XCTAssertEqual(consent["reviewed_head_sha"], "aaaaaaa")
    }

    func testConfirmationAlertListsHumanStatusWithoutIdPrefix() {
        let confirmation = ChatViewModel.MergeRevisionConfirmation(
            workItemID: "root",
            revisions: [
                OpenMergeRevision(id: "r1", label: "rev-a", status: "active"),
                OpenMergeRevision(id: "r2", label: "rev-b", status: "todo"),
                OpenMergeRevision(id: "r3", label: "rev-c", status: "blocked"),
            ],
            origin: .board
        )
        XCTAssertEqual(
            confirmation.alertMessage,
            "rev-a — running\nrev-b — queued\nrev-c — blocked\n\nThese revisions may still change this PR. Merge anyway?"
        )
        XCTAssertFalse(confirmation.alertMessage.contains("ID "))
        XCTAssertFalse(confirmation.alertMessage.contains("active"))
        XCTAssertFalse(confirmation.alertMessage.contains("todo"))
    }

    func testConfirmationDisplaysVerbAndPreservesWireStatus() throws {
        let data = Data(#"{"id":"revision","label":"fix","status":"active","status_label":"doing"}"#.utf8)
        let revision = try JSONDecoder().decode(OpenMergeRevision.self, from: data)
        let confirmation = ChatViewModel.MergeRevisionConfirmation(
            workItemID: "root", revisions: [revision], origin: .board
        )
        XCTAssertTrue(confirmation.alertMessage.contains("fix — running"))
        XCTAssertEqual(revision.wirePayload["status"], "active")
        XCTAssertEqual(revision.wirePayload["status_label"], "doing")
    }

    func testOpenRevisionConfirmationRequiresExplicitConsent() throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let revisions = [OpenMergeRevision(id: "revision", label: "ID-test", status: "blocked")]
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }

        model.mergingWhenReadyIDs.insert("root")
        model.mergeRequestIDsByTaskID["root"] = "request-" + "root"
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "root", requestID: model.mergeRequestIDsByTaskID["root"], revisions: revisions))
        XCTAssertTrue(requests.isEmpty)
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "root")
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.revisions, revisions)
        model.cancelMergeRevisionConfirmation(workItemID: "root", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertTrue(requests.isEmpty)
        XCTAssertNil(model.pendingMergeRevisionConfirmation)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("root"))

        model.mergingWhenReadyIDs.insert("root")
        model.mergeRequestIDsByTaskID["root"] = "request-" + "root"
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "root", requestID: model.mergeRequestIDsByTaskID["root"], revisions: revisions))
        model.confirmMergeRevision(workItemID: "root", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertNil(model.pendingMergeRevisionConfirmation)
        XCTAssertEqual(requests.last?["type"] as? String, "merge_when_ready")
        XCTAssertEqual(requests.last?["confirmed_revisions"] as? [[String: String]], revisions.map(\.wirePayload))
        XCTAssertTrue(model.mergingWhenReadyIDs.contains("root"))
    }

    func testSecondConfirmationIsQueuedWhileFirstIsPending() {
        let model = makeModel()
        let first = [OpenMergeRevision(id: "r1", label: "one", status: "open", statusLabel: "open")]
        let second = [OpenMergeRevision(id: "r2", label: "two", status: "blocked", statusLabel: "blocked")]
        model.mergingWhenReadyIDs = ["task_a", "task_b"]
        model.mergeRequestIDsByTaskID = Dictionary(uniqueKeysWithValues: ["task_a", "task_b"].map { ($0, "request-" + $0) })

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: first))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_b", requestID: model.mergeRequestIDsByTaskID["task_b"], revisions: second))

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "task_a")
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.revisions, first)
        XCTAssertEqual(model.queuedMergeRevisionConfirmations.map(\.workItemID), ["task_b"])
        XCTAssertEqual(model.queuedMergeRevisionConfirmations.first?.revisions, second)
    }

    func testConfirmingFirstPromotesQueuedSecondAndSendsOnlyFirstRevisions() async throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let first = [OpenMergeRevision(id: "r1", label: "one", status: "open")]
        let second = [OpenMergeRevision(id: "r2", label: "two", status: "blocked")]
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.mergingWhenReadyIDs = ["task_a", "task_b"]
        model.mergeRequestIDsByTaskID = Dictionary(uniqueKeysWithValues: ["task_a", "task_b"].map { ($0, "request-" + $0) })

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: first))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_b", requestID: model.mergeRequestIDsByTaskID["task_b"], revisions: second))
        model.confirmMergeRevision(workItemID: "task_a", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))

        XCTAssertEqual(requests.count, 1)
        XCTAssertEqual(requests[0]["type"] as? String, "merge_when_ready")
        XCTAssertEqual(requests[0]["work_item_id"] as? String, "task_a")
        XCTAssertEqual(requests[0]["confirmed_revisions"] as? [[String: String]], first.map(\.wirePayload))

        await waitForMainQueueTurn()

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "task_b")
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.revisions, second)
        XCTAssertTrue(model.queuedMergeRevisionConfirmations.isEmpty)
        XCTAssertEqual(requests.count, 1, "promoting the queued confirmation must not send merge_when_ready")
    }

    func testCancellingFirstPromotesQueuedSecondWithoutSending() async throws {
        let model = makeModel()
        let first = [OpenMergeRevision(id: "r1", label: "one", status: "open", statusLabel: "open")]
        let second = [OpenMergeRevision(id: "r2", label: "two", status: "blocked", statusLabel: "blocked")]
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.mergingWhenReadyIDs = ["task_a", "task_b"]
        model.mergeRequestIDsByTaskID = Dictionary(uniqueKeysWithValues: ["task_a", "task_b"].map { ($0, "request-" + $0) })

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: first))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_b", requestID: model.mergeRequestIDsByTaskID["task_b"], revisions: second))
        model.cancelMergeRevisionConfirmation(workItemID: "task_a", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertTrue(requests.isEmpty)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_a"))

        await waitForMainQueueTurn()

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "task_b")
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_b"))
        XCTAssertTrue(requests.isEmpty)
    }

    func testDeferredPromotionDoesNotOverwriteNewerPendingConfirmation() async throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let first = [OpenMergeRevision(id: "r1", label: "one", status: "open")]
        let second = [OpenMergeRevision(id: "r2", label: "two", status: "blocked")]
        let third = [OpenMergeRevision(id: "r3", label: "three", status: "open")]
        model.mergingWhenReadyIDs = ["task_a", "task_b", "task_c"]
        model.mergeRequestIDsByTaskID = Dictionary(uniqueKeysWithValues: ["task_a", "task_b", "task_c"].map { ($0, "request-" + $0) })

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: first))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_b", requestID: model.mergeRequestIDsByTaskID["task_b"], revisions: second))
        model.confirmMergeRevision(workItemID: "task_a", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertNil(model.pendingMergeRevisionConfirmation)

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_c", requestID: model.mergeRequestIDsByTaskID["task_c"], revisions: third))
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "task_c")

        await waitForMainQueueTurn()

        XCTAssertEqual(
            model.pendingMergeRevisionConfirmation?.workItemID, "task_c",
            "a confirmation that arrived into the empty slot must not be overwritten by deferred promotion"
        )
        XCTAssertEqual(model.queuedMergeRevisionConfirmations.map(\.workItemID), ["task_b"])
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_c"))
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_b"))
    }

    func testWorkErrorClearsPendingAndQueuedConfirmations() async {
        let model = makeModel()
        let first = [OpenMergeRevision(id: "r1", label: "one", status: "open", statusLabel: "open")]
        let second = [OpenMergeRevision(id: "r2", label: "two", status: "blocked", statusLabel: "blocked")]
        model.mergingWhenReadyIDs = ["task_a", "task_b"]
        model.mergeRequestIDsByTaskID = Dictionary(uniqueKeysWithValues: ["task_a", "task_b"].map { ($0, "request-" + $0) })

        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: first))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_b", requestID: model.mergeRequestIDsByTaskID["task_b"], revisions: second))
        model.applyEventForTest(.workError(message: "merge failed", requestId: nil))
        XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty)
        XCTAssertNil(model.pendingMergeRevisionConfirmation)

        await waitForMainQueueTurn()

        XCTAssertNil(model.pendingMergeRevisionConfirmation)
        XCTAssertTrue(model.queuedMergeRevisionConfirmations.isEmpty)
    }

    func testMismatchedConfirmAndCancelAreIgnored() throws {
        let model = makeModel()
        let revisions = [OpenMergeRevision(id: "r1", label: "one", status: "open", statusLabel: "open")]
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.mergingWhenReadyIDs.insert("task_a")
        model.mergeRequestIDsByTaskID["task_a"] = "request-" + "task_a"
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: "task_a", requestID: model.mergeRequestIDsByTaskID["task_a"], revisions: revisions))

        model.confirmMergeRevision(workItemID: "task_other", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        model.cancelMergeRevisionConfirmation(workItemID: "task_other", confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.workItemID, "task_a")
        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.revisions, revisions)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_a"))
        XCTAssertTrue(requests.isEmpty)
    }

    func testViewerOriginPresentsOnViewerWhenOpenAndFallsBackToBoardWhenClosed() {
        let model = makeModel()
        let task = makeMergeTask(id: "task_v")
        model.taskIndexByID = [task.id: task]
        model.isReviewGuideViewerWindowOpen = true
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task, origin: .reviewGuideViewer)
        model.applyEventForTest(.mergeConfirmationRequired(
            workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id],
            revisions: [OpenMergeRevision(id: "r", label: "L", status: "open", statusLabel: "open")]
        ))

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.origin, .reviewGuideViewer)
        XCTAssertTrue(model.shouldPresentMergeRevisionConfirmation(on: .reviewGuideViewer))
        XCTAssertFalse(model.shouldPresentMergeRevisionConfirmation(on: .board))
        XCTAssertEqual(model.mergeRevisionConfirmation(for: .reviewGuideViewer)?.workItemID, task.id)
        XCTAssertNil(model.mergeRevisionConfirmation(for: .board))

        model.isReviewGuideViewerWindowOpen = false
        XCTAssertFalse(model.shouldPresentMergeRevisionConfirmation(on: .reviewGuideViewer))
        XCTAssertTrue(model.shouldPresentMergeRevisionConfirmation(on: .board))
        XCTAssertEqual(model.mergeRevisionConfirmation(for: .board)?.workItemID, task.id)
        XCTAssertNil(model.mergeRevisionConfirmation(for: .reviewGuideViewer))
    }

    func testBoardOriginDoesNotPresentOnViewerEvenWhenViewerIsOpen() {
        let model = makeModel()
        let task = makeMergeTask(id: "task_board")
        model.taskIndexByID = [task.id: task]
        model.isReviewGuideViewerWindowOpen = true
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task, origin: .board)
        model.applyEventForTest(.mergeConfirmationRequired(
            workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id],
            revisions: [OpenMergeRevision(id: "r", label: "L", status: "open", statusLabel: "open")]
        ))

        XCTAssertEqual(model.pendingMergeRevisionConfirmation?.origin, .board)
        XCTAssertTrue(model.shouldPresentMergeRevisionConfirmation(on: .board))
        XCTAssertFalse(model.shouldPresentMergeRevisionConfirmation(on: .reviewGuideViewer))
    }

    func testConfirmationAlertModifierHostsOnEachSurface() {
        let model = makeModel()
        model.isReviewGuideViewerWindowOpen = true
        model.mergingWhenReadyIDs.insert("root")
        model.mergeRequestIDsByTaskID["root"] = "request-" + "root"
        model.mergeRevisionConfirmationOrigins["root"] = .reviewGuideViewer
        model.handleMergeConfirmation(
            workItemID: "root", requestID: model.mergeRequestIDsByTaskID["root"],
            revisions: [OpenMergeRevision(id: "r", label: "L", status: "open", statusLabel: "open")]
        )

        let board = NSHostingView(
            rootView: Text("board").mergeRevisionConfirmationAlert(model: model, surface: .board)
        )
        let viewer = NSHostingView(
            rootView: Text("viewer").mergeRevisionConfirmationAlert(model: model, surface: .reviewGuideViewer)
        )
        board.frame = NSRect(x: 0, y: 0, width: 200, height: 80)
        viewer.frame = NSRect(x: 0, y: 0, width: 200, height: 80)
        board.layoutSubtreeIfNeeded()
        viewer.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(board.fittingSize.width, 0)
        XCTAssertGreaterThan(viewer.fittingSize.width, 0)
        XCTAssertTrue(model.shouldPresentMergeRevisionConfirmation(on: .reviewGuideViewer))
        XCTAssertFalse(model.shouldPresentMergeRevisionConfirmation(on: .board))
    }

    func testNilFindingsReplyDoesNotClearADifferentSeries() {
        let model = makeModel()
        let findingsA = ReviewGuideFindings(
            statusText: "series A status",
            addendumMarkdown: "## A"
        )
        model.applyEventForTest(.reviewGuideFindings(rootTaskId: "root", seriesId: "series_a", findings: findingsA))
        XCTAssertEqual(model.reviewGuideFindingsBySeriesID["series_a"], findingsA)

        model.applyEventForTest(.reviewGuideFindings(rootTaskId: "root", seriesId: "series_b", findings: nil))
        XCTAssertEqual(
            model.reviewGuideFindingsBySeriesID["series_a"], findingsA,
            "a nil reply for series B must not clear cached series A"
        )
        XCTAssertNil(model.reviewGuideFindingsBySeriesID["series_b"])

        model.applyEventForTest(.reviewGuideFindings(rootTaskId: "root", seriesId: "series_a", findings: nil))
        XCTAssertNil(model.reviewGuideFindingsBySeriesID["series_a"])
    }

    func testNonNilFindingsRepliesAreKeyedBySeries() {
        let model = makeModel()
        let findingsA = ReviewGuideFindings(statusText: "A", addendumMarkdown: "## A")
        let findingsB = ReviewGuideFindings(statusText: "B", addendumMarkdown: "## B")
        model.applyEventForTest(.reviewGuideFindings(rootTaskId: "root", seriesId: "series_a", findings: findingsA))
        model.applyEventForTest(.reviewGuideFindings(rootTaskId: "root", seriesId: "series_b", findings: findingsB))

        XCTAssertEqual(model.reviewGuideFindingsBySeriesID["series_a"], findingsA)
        XCTAssertEqual(model.reviewGuideFindingsBySeriesID["series_b"], findingsB)

        let findingsA2 = ReviewGuideFindings(statusText: "A2", addendumMarkdown: "## A2")
        model.applyEventForTest(.reviewGuideFindings(rootTaskId: "root", seriesId: "series_a", findings: findingsA2))
        XCTAssertEqual(model.reviewGuideFindingsBySeriesID["series_a"], findingsA2)
        XCTAssertEqual(
            model.reviewGuideFindingsBySeriesID["series_b"], findingsB,
            "a non-nil reply for series A must not replace series B"
        )
    }

    func testFindingsProjectionPreservesEngineTextAndOptionalCompatibility() {
        XCTAssertNil(ReviewGuideFindings.parse(nil))
        let state = ReviewGuideFindings.parse([
            "status_text": "AI review found 1 issue; fixes complete",
            "addendum_markdown": "## Addendum\n\n- [high] Check bounds — ID example (done)"
        ])
        XCTAssertEqual(state?.statusText, "AI review found 1 issue; fixes complete")
        XCTAssertTrue(state?.addendumMarkdown.contains("Check bounds") == true)
    }

    // MARK: - Helpers

    /// A click while disconnected is dropped by the client with no reply, so
    /// it must leave no in-flight entry behind.
    func testMergeWhenReadyWhileDisconnectedLeavesNoInFlightState() {
        let model = makeModel()
        model.mergeWhenReady(for: makeMergeTask(id: "task_dc"), origin: .board)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains("task_dc"))
        XCTAssertNil(model.mergeRevisionConfirmationOrigins["task_dc"])
        XCTAssertEqual(model.mergeErrorNoticesByTaskID["task_dc"], "This PR’s merge request could not be sent; reconnect to Boss and try again.")
    }

    func testOpenReviewTerminalWhileDisconnectedLeavesNoLoadingState() {
        let model = makeModel()
        model.openReviewTerminal(for: makeMergeTask(id: "task_dc"))
        XCTAssertFalse(model.openingReviewTerminalIDs.contains("task_dc"))
        if case .loading = model.reviewTerminalVM.state { XCTFail("terminal stuck loading") }
        model.openLiveWorkspaceTerminal(for: makeMergeTask(id: "task_dc"))
        XCTAssertFalse(model.openingLiveWorkspaceTerminalIDs.contains("task_dc"))
        if case .loading = model.reviewTerminalVM.state { XCTFail("terminal stuck loading") }
    }

    func testPlannerActionWhileDisconnectedLeavesNoInFlightState() {
        let model = makeModel()
        model.releaseProject(projectID: "p1")
        model.unpopulateProject(projectID: "p1", runID: "r1")
        XCTAssertTrue(model.plannerActionInFlightProjectIDs.isEmpty)
    }

    private func makeModel() -> ChatViewModel {
        ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
    }

    private func makeMergeTask(id: String) -> WorkTask {
        WorkTask(
            id: id,
            productID: "prod_test",
            projectID: nil,
            kind: "task",
            name: "Merge me",
            description: "",
            status: "in_review",
            priority: "medium",
            ordinal: nil,
            prURL: "https://github.com/x/y/pull/1",
            deletedAt: nil,
            createdAt: "2026-05-14T00:00:00Z",
            updatedAt: "2026-05-14T00:00:00Z"
        )
    }

    private func pendingDesignPlanSignoff(proposalId: String) -> WorkDesignPlanSignoff {
        WorkDesignPlanSignoff(
            state: .pendingMerge,
            proposalId: proposalId,
            reviewedPrUrl: "https://github.com/x/y/pull/1",
            reviewedPrHeadSha: "aaaaaaa",
            inScopeEntryCount: 2,
            estimatedChangedFiles: 6,
            estimatedChangedLines: 150,
            sizeSignoffRequired: true,
            sizeSummary: "2 implementation tasks (~6 files, ~150 lines)",
            scopeDecisions: ["Decision S1: Keep flag experimental."],
            approvalStatement: "Choosing Merge approves this 2-task plan for commit aaaaaaa.",
            blocksMerge: false
        )
    }

    private func waitForMainQueueTurn() async {
        await withCheckedContinuation { continuation in
            DispatchQueue.main.async {
                continuation.resume()
            }
        }
    }
}

@MainActor
final class ReviewGuideWindowCloseTests: XCTestCase {
    private func startMerge(
        origin: ChatViewModel.MergeRevisionConfirmationOrigin = .reviewGuideViewer,
        windowOpen: Bool = true
    ) -> (ChatViewModel, WorkTask) {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let task = WorkTask(
            id: "card", productID: "prod_test", projectID: nil, kind: "task",
            name: "Merge me", description: "", status: "in_review", priority: "medium",
            ordinal: nil, prURL: "https://github.com/x/y/pull/1", deletedAt: nil,
            createdAt: "2026-05-14T00:00:00Z", updatedAt: "2026-05-14T00:00:00Z"
        )
        model.isReviewGuideViewerWindowOpen = windowOpen
        model.engine.simulateConnectedForTesting = true
        model.mergeWhenReady(for: task, origin: origin)
        XCTAssertNotNil(model.mergeRequestIDsByTaskID[task.id])
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
        return (model, task)
    }

    private func accept(_ model: ChatViewModel, task: WorkTask) {
        model.applyEventForTest(.mergeWhenReadyAccepted(
            workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id],
            prURL: task.prURL!, action: "merge_requested"
        ))
    }

    func testAcceptFromViewerWindowRequestsClose() {
        let (model, task) = startMerge()
        accept(model, task: task)
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 1)
    }

    func testAcceptFromBoardOrInlineGuideDoesNotClose() {
        let (model, task) = startMerge(origin: .board)
        accept(model, task: task)
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
    }

    func testViewerOriginWithoutOpenWindowDoesNotClose() {
        let (model, task) = startMerge(windowOpen: false)
        model.isReviewGuideViewerWindowOpen = true
        accept(model, task: task)
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
    }

    func testStaleReplyDoesNotClose() {
        let (model, task) = startMerge()
        model.applyEventForTest(.mergeWhenReadyAccepted(
            workItemID: task.id, requestID: "other", prURL: task.prURL!, action: "merge_requested"
        ))
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
    }

    func testFailedRequestKeepsViewerOpenAndRetainsError() {
        let (model, task) = startMerge()
        model.applyEventForTest(.workError(message: "Merge rejected", requestId: model.mergeRequestIDsByTaskID[task.id]))
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
        XCTAssertTrue(model.isReviewGuideViewerWindowOpen)
        XCTAssertEqual(model.mergeErrorNoticesByTaskID[task.id], "Merge rejected")
    }

    func testRevisionConfirmationKeepsViewerOpenUntilAcceptance() throws {
        let (model, task) = startMerge()
        model.applyEventForTest(.mergeConfirmationRequired(
            workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id],
            revisions: [OpenMergeRevision(id: "revision", label: "Revision", status: "open")]
        ))
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
        XCTAssertTrue(model.isReviewGuideViewerWindowOpen)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id))
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
        accept(model, task: task)
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 1)
    }

    func testClosedAndReopenedViewerDoesNotInheritCloseRequest() {
        let (model, task) = startMerge()
        model.isReviewGuideViewerWindowOpen = false
        model.isReviewGuideViewerWindowOpen = true
        accept(model, task: task)
        XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0)
        XCTAssertTrue(model.isReviewGuideViewerWindowOpen)
    }

    func testReplacementDocumentDoesNotInheritCloseRequest() {
        for replacement in ["guide", "description", "reopened description"] {
            let (model, task) = startMerge()
            if replacement == "guide" {
                model.openReviewGuide(versionId: "other-version", rootTaskId: "other-card")
            } else {
                if replacement == "reopened description" { model.isReviewGuideViewerWindowOpen = false }
                model.openLoadedMarkdown(title: "Another document", markdown: "Description")
                model.isReviewGuideViewerWindowOpen = true
            }
            accept(model, task: task)
            XCTAssertEqual(model.reviewGuideViewerCloseRequest, 0, replacement)
            XCTAssertTrue(model.isReviewGuideViewerWindowOpen, replacement)
        }
    }
}
