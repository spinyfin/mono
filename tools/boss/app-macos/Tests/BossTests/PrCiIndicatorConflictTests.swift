import XCTest
@testable import Boss

final class PrCiIndicatorConflictTests: XCTestCase {

    @MainActor
    func testMergeStatusIconComesFromTheEnginePayloadNotRawConflictSignals() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload: [String: Any] = [
            "id": "conflict-card", "product_id": "product", "kind": "chore",
            "name": "Conflict card", "description": "", "status": "in_review",
            "created_at": "2026-11-14", "updated_at": "2026-11-14",
            "pr_mergeable_state": "conflicting",
            "pr_url": "https://github.com/x/y/pull/42",
        ]
        for deferred in [nil, true, false] as [Bool?] {
            payload["conflict_resolution_deferred"] = deferred
            let task = try XCTUnwrap(client.parseTask(payload))
            let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
            let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
            XCTAssertTrue(merge.isAbsent, "no engine status, so no merge status (deferred: \(String(describing: deferred)))")
        }
        for (tone, expected) in [("pending", WorkCardStatus.Tone.pending), ("attention", .attention)] {
            payload["merge_popover_status"] = ["summary": "Merge: conflicts", "detail": "Conflicts.", "tone": tone]
            let task = try XCTUnwrap(client.parseTask(payload))
            let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
            let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
            XCTAssertEqual(merge.tone, expected)
            XCTAssertEqual(merge.summary, "Merge: conflicts")
        }
    }
}
