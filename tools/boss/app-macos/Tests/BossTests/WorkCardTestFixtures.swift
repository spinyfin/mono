import XCTest

@testable import Boss

/// Work-card fixtures shared by the card snapshot and live-status suites,
/// which can land in different test bundles.
protocol WorkCardFixtures: XCTestCase {}

extension WorkCardFixtures {
    static func makeLiveState(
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

    static func makeTask(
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
