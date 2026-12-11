import XCTest
@testable import Boss

/// Covers the durable `deferred` (future-scope) classification on the
/// kanban model: it decodes from the wire, defaults to `false` when absent
/// (legacy rows), and keeps future work in Backlog until approved.
@MainActor
final class DeferredFutureScopeTests: XCTestCase {

    private func basePayload(deferred: Any? = nil) -> [String: Any] {
        var payload: [String: Any] = [
            "id": "task_deferred_1",
            "product_id": "prod_test",
            "kind": "chore",
            "name": "Future work",
            "description": "",
            "status": "todo",
            "created_at": "2026-07-24T00:00:00Z",
            "updated_at": "2026-07-24T00:00:00Z",
        ]
        if let deferred {
            payload["deferred"] = deferred
        }
        return payload
    }

    func testDeferredDecodesTrue() {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let task = client.parseTask(basePayload(deferred: true))
        XCTAssertEqual(task?.deferred, true)
    }

    func testDeferredDefaultsFalseWhenAbsent() {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let task = client.parseTask(basePayload())
        XCTAssertEqual(task?.deferred, false, "a legacy row without the field must decode as not-deferred")
    }

    func testDeferredAlwaysRoutesToBacklog() {
        for status in ["todo", "blocked", "active", "in_review", "done"] {
            var task = makeTask(deferred: true)
            task.status = status
            task.autostart = true
            task.blockedReason = "ci_failure"
            task.mergeQueueState = "queued"
            XCTAssertEqual(task.boardColumn, .backlog, status)
        }
    }

    func testApprovalReturnsQueuedWorkToDoing() {
        var task = makeTask(deferred: true)
        task.autostart = true
        XCTAssertEqual(task.boardColumn, .backlog)
        task.deferred = false
        XCTAssertEqual(task.boardColumn, .doing)
    }

    private func makeTask(deferred: Bool) -> WorkTask {
        var task = WorkTask(
            id: "task_\(UUID().uuidString)",
            productID: "prod_test",
            projectID: nil,
            kind: "chore",
            name: "Test item",
            description: "",
            status: "todo",
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-07-24T00:00:00Z",
            updatedAt: "2026-07-24T00:00:00Z"
        )
        task.deferred = deferred
        return task
    }
}
