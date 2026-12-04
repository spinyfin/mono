import XCTest
@testable import Boss

@MainActor
final class WorkerLivenessRecheckTests: XCTestCase {
    private func worker(hung: Bool) -> WorkerLiveState {
        WorkerLiveState(name: "Spock", slotId: 1, runId: "run", model: "gpt-6", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: "Exploring codebase with grep and read", liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true, hungSince: hung ? "2026-12-03T12:00:00Z" : nil)
    }

    private func fixture() -> (ChatViewModel, WorkCardRenderState) {
        let model = ChatViewModel(socketPath: "/tmp/worker-recheck-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        let task = WorkTask(id: "card", productID: "product", projectID: nil, kind: "chore",
            name: "Worker card", description: "", status: "active", priority: "medium", ordinal: nil,
            prURL: nil, deletedAt: nil, createdAt: "", updatedAt: "")
        model.choresByProductID = ["product": [task]]
        model.taskRuntimesByID = [task.id: WorkTaskRuntime(workItemID: task.id, executionStatus: "running",
            runStatus: "running", executionID: "run", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil)]
        model.liveWorkerStates.update(states: [worker(hung: true)])
        let row = WorkCardRenderState(model: model, id: task.id, column: .doing, style: .classic)
        model.presentationUpdates.flush()
        return (model, row)
    }

    private func status(_ row: WorkCardRenderState) -> WorkCardStatus {
        row.value!.snapshot.statuses.first { $0.id == .worker }!
    }

    func testAttentionClickChecksAndRendersOnlyTheMatchingReply() throws {
        let (model, row) = fixture()
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        XCTAssertEqual(status(row).popoverTitle ?? status(row).summary, "Worker: Spock")
        XCTAssertTrue(status(row).iconLabel.contains("Hung — driver has stopped responding"))
        XCTAssertEqual(status(row).detail.components(separatedBy: "\n").first, "gpt-6")
        XCTAssertFalse(status(row).detail.contains("Spock"))
        let requestID = try XCTUnwrap(model.recheckWorker(status(row)))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).workerCheck, .checking)
        XCTAssertEqual(requests.last?["type"] as? String, "recheck_worker_liveness")
        XCTAssertEqual(requests.last?["run_id"] as? String, "run")
        XCTAssertNil(model.recheckWorker(status(row)), "duplicate clicks coalesce")
        model.applyEventForTest(.workerLiveStatesList(states: [worker(hung: true)]))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).workerCheck, .checking, "an unrelated push cannot complete the check")
        model.applyEventForTest(.workerLiveStatesList(states: [worker(hung: false)], requestID: requestID))
        model.presentationUpdates.flush()
        XCTAssertNil(status(row).workerCheck)
        XCTAssertEqual(status(row).tone, .progress)
        XCTAssertEqual(status(row).popoverTitle ?? status(row).summary, "Worker: Spock")
        XCTAssertTrue(status(row).iconLabel.contains("Agent is actively working"))
        XCTAssertFalse(status(row).detail.contains("Hung"))
        XCTAssertNil(model.recheckWorker(status(row)), "healthy icons do not probe")
        XCTAssertEqual(requests.count, 1)
    }

    func testAutomaticRecoveryUpdatesMountedCardWithoutClick() {
        let (model, row) = fixture()
        XCTAssertEqual(status(row).tone, .attention)
        // Only the hung overlay changes; activity, summary and timestamps match.
        model.applyEventForTest(.workerLiveStatesList(states: [worker(hung: false)]))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).tone, .progress)
        XCTAssertFalse(status(row).summary.contains("Hung"))
    }

    func testStillHungAndErrorsNeverHideAttention() throws {
        let (model, row) = fixture()
        let requestID = try XCTUnwrap(model.recheckWorker(status(row)))
        model.applyEventForTest(.workerLiveStatesList(states: [worker(hung: true)], requestID: requestID))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).tone, .attention)
        XCTAssertNil(status(row).workerCheck)
        let nextID = try XCTUnwrap(model.recheckWorker(status(row)))
        model.applyEventForTest(.workError(message: "Probe failed", requestId: nextID))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).workerCheck, .failed("Probe failed"))
        XCTAssertEqual(status(row).tone, .attention)
        XCTAssertNil(model.workErrorMessage, "check failures stay inside the popover")
    }

    func testFailedCheckClearsWhenPushRecoversTheWorker() throws {
        let (model, row) = fixture()
        let requestID = try XCTUnwrap(model.recheckWorker(status(row)))
        model.applyEventForTest(.workError(message: "Probe failed", requestId: requestID))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).workerCheck, .failed("Probe failed"))
        model.applyEventForTest(.workerLiveStatesList(states: [worker(hung: false)]))
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).tone, .progress)
        XCTAssertNil(status(row).workerCheck)
        XCTAssertTrue(model.liveWorkerStates.checksByRunID.isEmpty)
    }

    func testReconnectClearsFailuresAndEndedRunsDiscardPendingChecks() throws {
        let (model, row) = fixture()
        model.recheckWorker(status(row))
        model.liveWorkerStates.markFeedUnavailable()
        model.liveWorkerStates.update(states: [worker(hung: true)])
        XCTAssertTrue(model.liveWorkerStates.checksByRunID.isEmpty)
        let requestID = try XCTUnwrap(model.recheckWorker(status(row)))
        model.liveWorkerStates.update(states: [])
        XCTAssertTrue(model.liveWorkerStates.checksByRunID.isEmpty)
        XCTAssertFalse(model.liveWorkerStates.finishCheck(requestID: requestID, error: "Late failure"))
        XCTAssertTrue(model.liveWorkerStates.checksByRunID.isEmpty)
    }

    func testDisconnectEndsCheckingWithoutClearingTheVerdict() {
        let (model, row) = fixture()
        model.recheckWorker(status(row))
        model.liveWorkerStates.markFeedUnavailable()
        model.presentationUpdates.flush()
        XCTAssertEqual(status(row).workerCheck, .failed("Engine disconnected. Click to try again."))
        XCTAssertEqual(status(row).tone, .attention)
    }
}
