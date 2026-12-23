import XCTest
@testable import Boss

/// Unit tests for `WorkCardLiveStatus` (entry 6 observation detach).
/// Extracted from `WorkCardSnapshotTests.swift` to keep that file under the
/// repository line-count limit.
@MainActor
final class WorkCardLiveStatusTests: XCTestCase {

    /// Live-status resolution is pure and lives outside the card so the
    /// column container can stamp it into the snapshot without the card
    /// observing `LiveWorkerStateStore`.
    func testLiveStatusNilOutsideDoing() {
        let task = Self.makeTask(status: "active")
        let live = Self.makeLiveState(liveStatus: "Working")
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .backlog, runtime: nil, liveState: live
        ))
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .review, runtime: nil, liveState: live
        ))
    }

    func testLiveStatusDispatchPendingWithoutReasonIsAnUnexpectedState() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "ready",
            runStatus: nil,
            executionID: "exec-1",
            dispatchRetryAt: nil,
            dispatchWaitReason: nil,
            dispatchWaitSince: nil
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Unexpected state — the engine sent no reason for this wait"
        )
    }

    func testLiveStatusClaimedWithoutEngineReasonIsUnexpected() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "claimed",
            runStatus: nil,
            executionID: "exec-1",
            dispatchRetryAt: nil,
            dispatchWaitReason: nil,
            dispatchWaitSince: nil
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Unexpected state — the engine sent no reason for this wait"
        )
    }

    func testLiveStatusDispatchPendingNotReadyIsQueued() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "waiting_dependency",
            runStatus: nil,
            executionID: nil,
            dispatchRetryAt: nil,
            dispatchWaitReason: "project_order",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "waiting for an earlier task in its project"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Queued — waiting for an earlier task in its project"
        )
    }

    func testLiveStatusUsesDispatcherWaitReason() {
        let task = Self.makeTask(status: "todo", autostart: true)
        let runtime = WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "ready",
            runStatus: nil,
            executionID: "exec-1",
            dispatchRetryAt: nil,
            dispatchWaitReason: "pool_exhausted",
            dispatchWaitSince: nil,
            dispatchWaitLabel: "worker pool full"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: runtime, liveState: nil
            ),
            "Queued — worker pool full"
        )
    }

    func testLiveStatusPrefersRecoveryOverLiveStatus() {
        let task = Self.makeTask(status: "active")
        let live = Self.makeLiveState(
            liveStatus: "Editing Models.swift",
            recoveryStatus: "Recovering from API error…"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: nil, liveState: live
            ),
            "Recovering from API error…"
        )
    }

    func testLiveStatusNilDuringConflictRemediation() {
        var task = Self.makeTask(status: "blocked")
        task.blockedReason = "merge_conflict"
        let live = Self.makeLiveState(liveStatus: "Resolving")
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .doing, runtime: nil, liveState: live
        ))
    }

    /// A held card whose reviewers live on another work item (a revision's
    /// PR review is bound to the chain root) still says it is in AI review.
    func testLiveStatusNamesAIReviewWhenCardHasNoWorkerOfItsOwn() {
        var task = Self.makeTask(status: "active")
        task.aiReviewing = true
        task.aiReviewStage = "reviewers"
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(task: task, column: .doing, runtime: nil, liveState: nil),
            "AI review in progress"
        )
        task.aiReviewStage = "consolidation"
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(task: task, column: .doing, runtime: nil, liveState: nil),
            "Consolidating review findings"
        )
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: task, column: .doing, runtime: nil, liveState: Self.makeLiveState(liveStatus: "Reading")
        ))
    }

    func testLiveStatusPassesThroughWorkerLiveStatus() {
        let task = Self.makeTask(status: "active")
        let live = Self.makeLiveState(liveStatus: "Editing Models.swift")
        XCTAssertEqual(
            WorkCardLiveStatus.resolve(
                task: task, column: .doing, runtime: nil, liveState: live
            ),
            "Editing Models.swift"
        )
    }

    // MARK: - Helpers

    private static func makeLiveState(
        liveStatus: String?,
        recoveryStatus: String? = nil
    ) -> WorkerLiveState {
        WorkerLiveState(
            slotId: 1,
            runId: "exec-1",
            model: "m",
            shellPid: 1,
            lastEventAt: "t",
            currentTool: nil,
            lastToolEndedAt: nil,
            activity: .working,
            liveStatus: liveStatus,
            liveStatusAt: "t",
            recoveryStatus: recoveryStatus,
            tmuxHosted: nil
        )
    }

    private static func makeTask(
        id: String = "task_\(UUID().uuidString)",
        productID: String = "prod_test",
        projectID: String? = nil,
        kind: String = "chore",
        name: String = "Test work",
        status: String = "todo",
        priority: String = "medium",
        prURL: String? = nil,
        autostart: Bool = false,
        createdAt: String = "2026-05-14T00:00:00Z",
        updatedAt: String = "2026-05-14T00:00:00Z",
        deletedAt: String? = nil
    ) -> WorkTask {
        var task = WorkTask(
            id: id,
            productID: productID,
            projectID: projectID,
            kind: kind,
            name: name,
            description: "",
            status: status,
            priority: priority,
            ordinal: nil,
            prURL: prURL,
            deletedAt: deletedAt,
            createdAt: createdAt,
            updatedAt: updatedAt
        )
        task.autostart = autostart
        return task
    }
}
