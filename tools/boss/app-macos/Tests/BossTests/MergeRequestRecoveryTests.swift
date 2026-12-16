import XCTest
@testable import Boss

@MainActor
final class MergeRequestRecoveryTests: XCTestCase {
    func testUnansweredRequestAndRepeatClickHaveVisibleCardFeedback() throws {
        let (model, task, row) = fixture()
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        model.mergeWhenReady(for: task)
        model.mergeWhenReady(for: task)
        model.presentationUpdates.flush()
        XCTAssertEqual(sends, 1)
        XCTAssertNil(row.value?.mergeErrorMessage)
        XCTAssertEqual(row.value?.isRequestingMerge, true)
        let started = try XCTUnwrap(model.mergeRequestStartedAt[task.id])
        model.expireMergeRequest(for: task.id, startedAt: started)
        model.presentationUpdates.flush()
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertTrue(try XCTUnwrap(row.value?.mergeErrorMessage).contains("timed out"))
        model.mergeWhenReady(for: task)
        XCTAssertEqual(sends, 2)
        model.expireMergeRequest(for: task.id, startedAt: started)
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id), "an old deadline cannot release a new request")
    }

    func testErrorAndSendFailureReachCardAndAllowSecondClick() throws {
        let (model, task, row) = fixture()
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        model.mergeWhenReady(for: task)
        model.applyEventForTest(.workError(message: "Merge refused", requestId: nil))
        model.presentationUpdates.flush()
        XCTAssertEqual(row.value?.mergeErrorMessage, "Merge refused")
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        model.mergeWhenReady(for: task)
        XCTAssertEqual(sends, 2)
        model.applyEventForTest(.disconnected)
        model.engine.simulateConnectedForTesting = false
        model.mergeWhenReady(for: task)
        model.presentationUpdates.flush()
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertTrue(try XCTUnwrap(row.value?.mergeErrorMessage).contains("could not be sent"))
    }

    func testRepeatClickRePresentsUnansweredDecisionWithoutSending() async throws {
        let (model, task, row) = fixture()
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        model.mergeWhenReady(for: task)
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: revisions)
        let pending = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        model.mergeWhenReady(for: task)
        XCTAssertNil(model.pendingMergeRevisionConfirmation, "re-presentation needs a false-to-true transition")
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            DispatchQueue.main.async { continuation.resume() }
        }
        let repeated = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        model.presentationUpdates.flush()
        XCTAssertEqual(sends, 1)
        XCTAssertEqual(repeated.workItemID, pending.workItemID)
        XCTAssertEqual(repeated.revisions, pending.revisions)
        XCTAssertEqual(repeated.origin, pending.origin)
        XCTAssertNotEqual(repeated.id, pending.id)
        model.cancelMergeRevisionConfirmation(workItemID: task.id, confirmationID: pending.id)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: pending.id)
        XCTAssertEqual(model.pendingMergeRevisionConfirmation, repeated)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(row.value?.mergeErrorMessage, "the modal is the confirmation UI; no duplicate inline banner")
        model.confirmMergeRevision(workItemID: task.id, confirmationID: repeated.id)
        XCTAssertEqual(sends, 2)
    }

    func testOnlyMatchingRequestErrorReleasesGuardAndOldErrorCannotFailRetry() throws {
        let (model, task, row) = fixture()
        model.mergeWhenReady(for: task)
        let firstID = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        model.applyEventForTest(.workError(message: "Unknown product", requestId: "unrelated-read"))
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
        model.applyEventForTest(.workError(message: "Merge refused", requestId: firstID))
        model.presentationUpdates.flush()
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertEqual(row.value?.mergeErrorMessage, "Merge refused")
        model.mergeWhenReady(for: task)
        XCTAssertNotEqual(model.mergeRequestIDsByTaskID[task.id], firstID)
        model.applyEventForTest(.workError(message: "Old refusal", requestId: firstID))
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(model.mergeErrorNoticesByTaskID[task.id])
    }

    func testExpiredRepliesCannotSettleNewerRequestOrReplaceItsDecision() throws {
        let (model, task, _) = fixture()
        model.mergeWhenReady(for: task)
        let firstID = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        model.expireMergeRequest(for: task.id, startedAt: try XCTUnwrap(model.mergeRequestStartedAt[task.id]))
        model.mergeWhenReady(for: task)
        let secondID = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        let secondStarted = try XCTUnwrap(model.mergeRequestStartedAt[task.id])
        let changed = [OpenMergeRevision(id: "new-revision", label: "New findings", status: "open")]
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: task.id, requestID: firstID, revisions: revisions))
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: task.id, requestID: firstID, prURL: "u", action: "merge_requested"))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: task.id, requestID: nil, revisions: revisions))
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertEqual(model.mergeRequestIDsByTaskID[task.id], secondID)
        XCTAssertEqual(model.mergeRequestStartedAt[task.id], secondStarted)
        XCTAssertNil(model.pendingMergeRevisionConfirmation)
        XCTAssertNil(model.mergeFeedbackNotice)
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: task.id, requestID: secondID, revisions: changed))
        let decision = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        XCTAssertEqual(decision.revisions, changed)
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        model.applyEventForTest(.mergeConfirmationRequired(workItemID: task.id, requestID: firstID, revisions: revisions))
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: task.id, requestID: firstID, prURL: "u", action: "merge_requested"))
        XCTAssertEqual(model.pendingMergeRevisionConfirmation, decision)
        XCTAssertNil(model.mergeFeedbackNotice)
    }

    func testDismissedDialogCannotConfirmOrCancelLaterDecision() throws {
        let (model, task, _) = fixture()
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.mergeWhenReady(for: task)
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: revisions)
        let oldID = try XCTUnwrap(model.pendingMergeRevisionConfirmation?.id)
        model.cancelMergeRevisionConfirmation(workItemID: task.id, confirmationID: oldID)
        model.mergeWhenReady(for: task)
        model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: revisions)
        let decision = try XCTUnwrap(model.pendingMergeRevisionConfirmation)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: oldID)
        model.cancelMergeRevisionConfirmation(workItemID: task.id, confirmationID: oldID)
        XCTAssertEqual(requests.count, 2)
        XCTAssertEqual(model.pendingMergeRevisionConfirmation, decision)
        model.confirmMergeRevision(workItemID: task.id, confirmationID: decision.id)
        XCTAssertEqual(requests.count, 3)
        XCTAssertEqual(requests.last?["confirmed_revisions"] as? [[String: String]], revisions.map(\.wirePayload))
    }

    func testDisconnectAndReconnectClearPendingAndQueuedConsent() {
        for event in [EngineEvent.disconnected, .connected, .workError(message: "Failed", requestId: nil)] {
            let (model, task, _) = fixture()
            model.mergeWhenReady(for: task)
            model.handleMergeConfirmation(workItemID: task.id, requestID: model.mergeRequestIDsByTaskID[task.id], revisions: revisions)
            model.mergingWhenReadyIDs.insert("other")
            model.mergeRequestIDsByTaskID["other"] = "request-" + "other"
            model.handleMergeConfirmation(workItemID: "other", requestID: model.mergeRequestIDsByTaskID["other"], revisions: revisions)
            model.applyEventForTest(event)
            XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty)
            XCTAssertTrue(model.mergeRequestStartedAt.isEmpty)
            XCTAssertNil(model.pendingMergeRevisionConfirmation)
            XCTAssertTrue(model.queuedMergeRevisionConfirmations.isEmpty)
            XCTAssertNotNil(model.mergeErrorNoticesByTaskID[task.id])
            model.mergeWhenReady(for: task)
            XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        }
        let (restarted, _, _) = fixture()
        XCTAssertTrue(restarted.mergingWhenReadyIDs.isEmpty)
        XCTAssertNil(restarted.pendingMergeRevisionConfirmation)
    }

    private var revisions: [OpenMergeRevision] {
        [OpenMergeRevision(id: "revision", label: "Address findings", status: "blocked")]
    }

    private func fixture() -> (ChatViewModel, WorkTask, WorkCardRenderState) {
        let model = ChatViewModel(socketPath: "/tmp/boss-merge-recovery-\(UUID().uuidString).sock")
        let task = WorkTask(id: "merge-card", productID: "product", projectID: nil,
                            kind: "chore", name: "Merge changes", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        model.choresByProductID = ["product": [task]]
        model.engine.simulateConnectedForTesting = true
        let row = WorkCardRenderState(model: model, id: task.id, column: .review, style: .classic)
        return (model, task, row)
    }
}
