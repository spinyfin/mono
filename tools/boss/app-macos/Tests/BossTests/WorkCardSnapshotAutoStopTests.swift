import XCTest
@testable import Boss

/// Parsing, acknowledgement and visibility of the engine-stop notice.
@MainActor
final class WorkCardAutoStopNoticeTests: XCTestCase {

    // MARK: - Engine-stop notice

    func testAutoStopNoticeParsesTheWirePayloadAndNamesTheCause() throws {
        let notice = try XCTUnwrap(AutoStopNotice.parse([
            "audit_id": 41,
            "reason_code": "ghost_active_demoted",
            "detail": "item was active with no run ever started",
            "changed_at": "1799990000",
            "autostart_disabled": true,
            "execution_abandoned": true,
        ] as [String: Any]))
        XCTAssertEqual(notice.auditId, 41)
        XCTAssertEqual(notice.headline, "Engine stopped this — autostart off, queued run withdrawn")
        XCTAssertTrue(notice.summary.hasPrefix("Reason: ghost active demoted"), notice.summary)

        let abandonedOnly = AutoStopNotice(
            auditId: 1, reasonCode: "x", detail: nil, changedAt: "",
            autostartDisabled: false, executionAbandoned: true
        )
        XCTAssertEqual(abandonedOnly.headline, "Engine withdrew this item's queued run")
        let autostartOnly = AutoStopNotice(
            auditId: 1, reasonCode: "x", detail: nil, changedAt: "",
            autostartDisabled: true, executionAbandoned: false
        )
        XCTAssertEqual(autostartOnly.headline, "Engine turned off autostart")
    }

    func testAutoStopNoticeIsAbsentWhenTheEngineSendsNone() {
        XCTAssertNil(AutoStopNotice.parse(nil))
        XCTAssertNil(AutoStopNotice.parse(NSNull()))
        XCTAssertNil(AutoStopNotice.parse(["reason_code": "x"] as [String: Any]))
    }

    func testAcknowledgeAutoStopNoticeSendsTheAuditIdPatch() {
        let notice = AutoStopNotice(
            auditId: 41, reasonCode: "ghost_active_demoted", detail: nil, changedAt: "1799990000",
            autostartDisabled: true, executionAbandoned: false
        )
        let patch = notice.acknowledgePatch
        XCTAssertEqual(patch.count, 1)
        XCTAssertEqual((patch["acknowledge_auto_stop_through"] as? NSNumber)?.int64Value, 41)

        var task = Self.stoppedTask()
        task.autoStopNotice = notice
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.choresByProductID = ["prod_test": [task]]
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.acknowledgeAutoStopNotice(for: task)

        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent.first?["type"] as? String, "update_work_item")
        XCTAssertEqual(sent.first?["id"] as? String, "task_stop")
        let sentPatch = sent.first?["patch"] as? [String: Any]
        XCTAssertEqual((sentPatch?["acknowledge_auto_stop_through"] as? NSNumber)?.int64Value, 41)
    }

    func testAutoStopBannerIsHiddenWhileDispatchFailedReasonIsSet() {
        var task = Self.stoppedTask()
        task.autoStopNotice = AutoStopNotice(
            auditId: 1, reasonCode: "x", detail: nil, changedAt: "",
            autostartDisabled: true, executionAbandoned: false
        )
        XCTAssertNotNil(AutoStopNotice.visibleNotice(on: task))
        task.dispatchFailedReason = "cube_workspace_lease_failed"
        XCTAssertNil(AutoStopNotice.visibleNotice(on: task))
        task.autoStopNotice = nil
        task.dispatchFailedReason = nil
        XCTAssertNil(AutoStopNotice.visibleNotice(on: task))
    }

    private static func stoppedTask() -> WorkTask {
        WorkTask(
            id: "task_stop",
            productID: "prod_test",
            projectID: nil,
            kind: "chore",
            name: "Test work",
            description: "",
            status: "todo",
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-05-14T00:00:00Z",
            updatedAt: "2026-05-14T00:00:00Z"
        )
    }
}
