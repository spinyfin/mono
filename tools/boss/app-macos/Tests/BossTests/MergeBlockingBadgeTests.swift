import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class MergeBlockingBadgeTests: XCTestCase {

    private func makeReviewTask(mergeBlockingPayload: [String: Any]? = nil) throws -> WorkTask {
        var payload: [String: Any] = [
            "id": "task_mb_1",
            "product_id": "prod_test",
            "kind": "chore",
            "name": "Ship PR",
            "description": "",
            "status": "in_review",
            "pr_url": "https://github.com/brianduff/flunge/pull/2143",
            "created_at": "2026-12-02T00:00:00Z",
            "updated_at": "2026-12-02T00:00:00Z",
        ]
        payload["merge_blocking_state"] = mergeBlockingPayload
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        return try XCTUnwrap(client.parseTask(payload))
    }

    func testParsesMergeBlockingStateAndReplacesGenericWaitLine() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": "queue_rejected_conflict",
            "badge_label": "Queue rejected: conflict",
            "status_line": "Merge queue rejected due to a merge conflict",
            "tooltip": "The merge queue rejected this pull request because of a merge conflict.",
        ])

        XCTAssertEqual(task.mergeBlockingState?.kind, "queue_rejected_conflict")
        XCTAssertEqual(task.mergeBlockingState?.badgeLabel, "Queue rejected: conflict")

        var context = WorkCardSnapshotContext(column: .review)
        context.liveStatus = "Waiting — review complete; waiting for checks and merge handling"
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        XCTAssertEqual(snapshot.liveStatus, "Merge queue rejected due to a merge conflict")
        XCTAssertEqual(snapshot.mergeBlockingState, task.mergeBlockingState)

        // Clearing merge_blocking_state restores the normal wait line and hides the badge.
        let cleared = try makeReviewTask(mergeBlockingPayload: nil)
        let clearedSnapshot = WorkCardSnapshot.build(task: cleared, context: context)
        XCTAssertNil(clearedSnapshot.mergeBlockingState)
        XCTAssertEqual(
            clearedSnapshot.liveStatus,
            "Waiting — review complete; waiting for checks and merge handling"
        )
    }

    func testBadgeViewPropertiesAndHostingForEachKind() {
        let cases: [(kind: String, label: String, expectedResolving: Bool, expectedIcon: String, expectedTint: Color)] = [
            ("resolving_conflict", "Resolving conflict", true, "arrow.triangle.2.circlepath", .orange),
            ("conflict", "Conflict", false, "exclamationmark.triangle.fill", .red),
            ("queue_rejected_conflict", "Queue rejected: conflict", false, "exclamationmark.triangle.fill", .red),
            ("queue_rejected_ci", "Queue rejected: CI", false, "exclamationmark.triangle.fill", .red),
            ("queue_rejected", "Queue rejected", false, "exclamationmark.triangle.fill", .red),
            ("merge_blocked", "Merge blocked", false, "exclamationmark.triangle.fill", .red),
        ]

        for entry in cases {
            let state = WorkMergeBlockingState(
                kind: entry.kind,
                badgeLabel: entry.label,
                statusLine: "Status for \(entry.kind)",
                tooltip: "Tooltip for \(entry.kind)"
            )
            let badge = MergeBlockingBadge(state: state)
            XCTAssertEqual(badge.isResolving, entry.expectedResolving, "kind=\(entry.kind)")
            XCTAssertEqual(badge.systemImage, entry.expectedIcon, "kind=\(entry.kind)")
            XCTAssertEqual(badge.tint, entry.expectedTint, "kind=\(entry.kind)")

            let host = NSHostingView(rootView: badge)
            XCTAssertGreaterThan(host.fittingSize.width, 0, "kind=\(entry.kind) should render non-zero width")
            XCTAssertGreaterThan(host.fittingSize.height, 0, "kind=\(entry.kind) should render non-zero height")
        }
    }

    func testBadgeStripRendersWhenMergeBlockingStateIsPresent() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": "queue_rejected_ci",
            "badge_label": "Queue rejected: CI",
            "status_line": "Merge queue rejected due to failing checks",
            "tooltip": "The merge queue evicted this pull request because required checks failed.",
        ])
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        let slice = WorkBoardCardBadgeStripSlice(snapshot: snapshot)
        XCTAssertEqual(slice.mergeBlockingState?.badgeLabel, "Queue rejected: CI")

        let strip = WorkBoardCardBadgeStrip(slice: slice)
        let host = NSHostingView(rootView: strip)
        XCTAssertGreaterThan(host.fittingSize.width, 0)
    }
}
