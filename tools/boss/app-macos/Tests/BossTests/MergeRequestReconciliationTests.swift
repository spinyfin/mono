import XCTest
@testable import Boss

@MainActor
final class MergeRequestReconciliationTests: XCTestCase {
    func testSlowCorrelatedReplyClearsRepeatClickBannerAndCannotTimeOutLater() throws {
        let (model, task, row) = fixture()
        model.mergeWhenReady(for: task)
        let requestID = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
        // Model the observed 32-second request without a wall-clock test sleep.
        let started = ContinuousClock.now - .seconds(32)
        model.mergeRequestStartedAt[task.id] = started
        model.mergeWhenReady(for: task)
        model.presentationUpdates.flush()
        XCTAssertNil(row.value?.mergeErrorMessage)
        model.applyEventForTest(.workItemUpdated(item: .chore(outcome(task)), revision: nil))
        model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: task.id, requestID: requestID,
                                                       prURL: task.prURL!, action: "merge_requested"))
        model.expireMergeRequest(for: task.id, startedAt: started)
        XCTAssertNil(model.mergeFeedbackNotice)
        XCTAssertEqual(model.task(withID: task.id)?.mergePopoverStatus?.summary, "Merge: in queue")
        assertSettled(model, task, row)
    }

    func testEngineIntentSettlesMissingReplyThroughEveryCardUpdatePath() throws {
        for path in ["item", "tree", "runtime"] {
            let (model, task, row) = fixture()
            model.mergeWhenReady(for: task)
            let requestID = try XCTUnwrap(model.mergeRequestIDsByTaskID[task.id])
            let started = try XCTUnwrap(model.mergeRequestStartedAt[task.id])
            model.mergeWhenReady(for: task)
            let accepted = outcome(task)
            switch path {
            case "item": model.applyEventForTest(.workItemUpdated(item: .chore(accepted), revision: nil))
            case "tree": _ = model.applyWorkTreeBuckets(productID: task.productID, tasks: [], chores: [accepted])
            default:
                let runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: nil, runStatus: nil,
                    executionID: nil, dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)
                XCTAssertTrue(model.applyRuntimePatch(productID: task.productID,
                    cards: [WorkRuntimePatchCard(item: .chore(accepted), runtime: runtime)]))
            }
            model.expireMergeRequest(for: task.id, startedAt: started)
            // The late reply must not replace the newer engine projection.
            model.applyEventForTest(.mergeWhenReadyAccepted(workItemID: task.id, requestID: requestID,
                                                           prURL: task.prURL!, action: "merge_requested"))
            assertSettled(model, task, row)
            XCTAssertNil(model.mergeFeedbackNotice)
            XCTAssertEqual(row.value?.task.mergePopoverStatus?.summary, "Merge: in queue")
        }
    }

    func testEngineOutcomeAfterTimeoutOrDisconnectClearsUncertainty() throws {
        for disconnect in [false, true] {
            let (model, task, row) = fixture()
            model.mergeWhenReady(for: task)
            if disconnect {
                model.applyEventForTest(.disconnected)
            } else {
                model.expireMergeRequest(for: task.id, startedAt: try XCTUnwrap(model.mergeRequestStartedAt[task.id]))
            }
            XCTAssertNotNil(model.mergeErrorNoticesByTaskID[task.id])
            model.applyEventForTest(.workItemUpdated(item: .chore(outcome(task)), revision: nil))
            assertSettled(model, task, row)
        }
    }

    func testOldIntentUnrelatedCardAndReboundPRCannotSettlePendingRequest() {
        let (model, task, row) = fixture()
        let old = outcome(task, id: "old-intent")
        model.applyEventForTest(.workItemUpdated(item: .chore(old), revision: nil))
        model.mergeWhenReady(for: old)
        model.mergeWhenReady(for: old)
        model.applyEventForTest(.workItemUpdated(item: .chore(old), revision: nil))
        var rebound = outcome(task)
        rebound.prURL = "https://github.com/example/repo/pull/2"
        model.applyEventForTest(.workItemUpdated(item: .chore(rebound), revision: nil))
        let (_, other, _) = fixture(id: "other-card")
        let unrelated = outcome(other)
        model.applyEventForTest(.workItemUpdated(item: .chore(unrelated), revision: nil))
        model.presentationUpdates.flush()
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(row.value?.mergeErrorMessage)
        model.applyEventForTest(.workItemUpdated(item: .chore(outcome(task)), revision: nil))
        assertSettled(model, task, row)
    }

    func testEndedOutcomeSettlesRequestWithoutReportingSuccess() {
        let (model, task, row) = fixture()
        model.mergeWhenReady(for: task)
        model.mergeWhenReady(for: task)
        var ended = outcome(task)
        ended.mergeIntent?.status = "needs_review"
        ended.mergeIntent?.detail = "The PR changed after merge was requested."
        model.applyEventForTest(.workItemUpdated(item: .chore(ended), revision: nil))
        assertSettled(model, task, row)
        XCTAssertNil(model.mergeFeedbackNotice)
        XCTAssertEqual(row.value?.task.mergeIntent?.status, "needs_review")
    }

    func testKillSwitchRestoresReplyOnlySettlementAndCanBeEnabledAfterSnapshot() {
        let (model, task, row) = fixture(enabled: false)
        model.mergeWhenReady(for: task)
        model.mergeWhenReady(for: task)
        model.applyEventForTest(.workItemUpdated(item: .chore(outcome(task)), revision: nil))
        model.presentationUpdates.flush()
        XCTAssertTrue(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNotNil(row.value?.mergeErrorMessage)
        model.applyEventForTest(.featureFlagsList(flags: [flag(enabled: true)], experiments: []))
        assertSettled(model, task, row)
    }

    func testMergedCardSettlesPendingRequestAfterIntentLeavesProjection() {
        let (model, task, _) = fixture()
        model.mergeWhenReady(for: task)
        var merged = task
        merged.status = "done"
        merged.reviewSection = nil
        merged.mergeQueueState = nil
        model.applyDoneMetadata(WorkDoneMetadata(selection: WorkDoneSelection(expanded: [])), productID: task.productID)
        XCTAssertTrue(model.shouldOmitDoneTask(merged))
        model.applyEventForTest(.workItemUpdated(item: .chore(merged), revision: nil))
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id))
        XCTAssertNil(model.mergeRequestBaselines[task.id])
    }

    func testExpiredRecoveryCannotSettleLaterIntent() throws {
        let (model, task, _) = fixture()
        model.mergeWhenReady(for: task)
        model.expireMergeRequest(for: task.id, startedAt: try XCTUnwrap(model.mergeRequestStartedAt[task.id]))
        model.mergeRequestBaselines[task.id]?.startedAt = .now - .seconds(121)
        model.applyEventForTest(.workItemUpdated(item: .chore(outcome(task)), revision: nil))
        XCTAssertNotNil(model.mergeErrorNoticesByTaskID[task.id])
        XCTAssertNil(model.mergeRequestBaselines[task.id])
    }

    func testAbsentFlagUsesDefaultOn() {
        let (model, task, row) = fixture()
        model.featureFlags = []
        model.mergeWhenReady(for: task)
        model.applyEventForTest(.workItemUpdated(item: .chore(outcome(task)), revision: nil))
        assertSettled(model, task, row)
    }

    func testIntentIdentityDecodesAndOldEnginePayloadRemainsCompatible() {
        XCTAssertEqual(WorkMergeIntent.parse(["id": "intent", "status": "active"])?.id, "intent")
        XCTAssertNil(WorkMergeIntent.parse(["status": "active"])?.id)
    }

    private func assertSettled(_ model: ChatViewModel, _ task: WorkTask, _ row: WorkCardRenderState,
                               file: StaticString = #filePath, line: UInt = #line) {
        model.presentationUpdates.flush()
        XCTAssertFalse(model.mergingWhenReadyIDs.contains(task.id), file: file, line: line)
        XCTAssertNil(model.mergeRequestIDsByTaskID[task.id], file: file, line: line)
        XCTAssertNil(model.mergeRequestStartedAt[task.id], file: file, line: line)
        XCTAssertNil(model.mergeRequestBaselines[task.id], file: file, line: line)
        XCTAssertNil(row.value?.mergeErrorMessage, file: file, line: line)
        XCTAssertEqual(row.value?.isRequestingMerge, false, file: file, line: line)
    }

    private func outcome(_ task: WorkTask, id: String = "accepted-intent") -> WorkTask {
        var accepted = task
        accepted.mergeIntent = WorkMergeIntent(status: "active", id: id)
        accepted.mergePopoverStatus = WorkMergePopoverStatus(summary: "Merge: in queue",
            detail: "Waiting on the merge queue. Nothing is needed from you.", tone: "progress")
        return accepted
    }

    private func flag(enabled: Bool) -> FeatureFlag {
        FeatureFlag(name: ChatViewModel.mergeReconciliationFlagName, description: "", category: "merge",
                    defaultEnabled: true, enabled: enabled, capabilityPresent: nil)
    }

    private func fixture(enabled: Bool = true, id: String = "merge-card") -> (ChatViewModel, WorkTask, WorkCardRenderState) {
        let model = ChatViewModel(socketPath: "/tmp/boss-merge-reconcile-\(UUID().uuidString).sock")
        var task = WorkTask(id: id, productID: "product", projectID: nil, kind: "chore",
            name: "Merge reviewed changes", description: "", status: "in_review", priority: "medium",
            ordinal: nil, prURL: "https://github.com/example/repo/pull/1", deletedAt: nil, createdAt: "", updatedAt: "")
        task.reviewSection = .ready
        model.choresByProductID = [task.productID: [task]]
        model.featureFlags = [flag(enabled: enabled)]
        model.engine.simulateConnectedForTesting = true
        return (model, task, WorkCardRenderState(model: model, id: task.id, column: .review, style: .classic))
    }
}
