import XCTest
@testable import Boss

@MainActor
final class WorkCardWorkerRoleTests: XCTestCase {
    func testWorkerRoleUsesExecutionKindRatherThanActivityOrBadge() {
        func present(_ kind: String?, stage: String? = nil, pool: String? = nil) -> WorkCardAttachedWorker {
            WorkCardAttachedWorkers.present(WorkerLiveState(
                name: "Barclay", slotId: 1, runId: "worker", model: "model", shellPid: 0,
                lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
                liveStatus: "Reviewing some code", liveStatusAt: nil, recoveryStatus: nil,
                tmuxHosted: true, agentType: "coding", reviewStage: stage,
                executionKind: kind, pool: pool
            ), resolvingConflict: false)
        }
        XCTAssertEqual(present("revision_implementation").headline, "Worker: Barclay (Revising)")
        XCTAssertEqual(present("ci_remediation").role, "Fixing CI")
        XCTAssertEqual(present("pr_review", stage: "consolidation").role, "Supervising review")
        XCTAssertEqual(present("pr_review", stage: "reviewers").role, "Reviewing")
        XCTAssertEqual(present(nil, pool: "review").role, "Reviewing")
        XCTAssertEqual(present("future_kind").headline, "Worker: Barclay (Working)")
        XCTAssertEqual(present(nil).role, "Working")
    }

}
