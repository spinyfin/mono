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

    private static func mergeHandoffRuntime(reason: String) -> WorkTaskRuntime {
        WorkTaskRuntime(
            workItemID: "task_mb_1",
            executionStatus: nil,
            runStatus: nil,
            executionID: nil,
            dispatchRetryAt: nil,
            dispatchWaitReason: reason,
            dispatchWaitSince: nil
        )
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
        context.runtime = Self.mergeHandoffRuntime(reason: "review_complete")
        context.liveStatus = "Waiting — review complete; waiting for checks and merge handling"
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        XCTAssertNil(snapshot.liveStatus)
        XCTAssertEqual(snapshot.mergeBlockingState, task.mergeBlockingState)

        // Clearing merge_blocking_state restores the normal wait line and hides the badge.
        let cleared = try makeReviewTask(mergeBlockingPayload: nil)
        let clearedSnapshot = WorkCardSnapshot.build(task: cleared, context: context)
        XCTAssertNil(clearedSnapshot.mergeBlockingState)
        XCTAssertNil(clearedSnapshot.liveStatus)
    }

    func testBadgeViewPropertiesAndHostingForEachKind() {
        let cases: [(kind: String, label: String, expectedResolving: Bool, expectedIcon: String, expectedTint: Color)] = [
            (MergeBlockingKind.resolvingConflict, "Resolving conflict", true, "arrow.triangle.2.circlepath", .orange),
            (MergeBlockingKind.conflict, "Conflict", false, "exclamationmark.triangle.fill", .red),
            (MergeBlockingKind.queueRejectedConflict, "Queue rejected: conflict", false, "exclamationmark.triangle.fill", .red),
            (MergeBlockingKind.queueRejectedCi, "Queue rejected: CI", false, "exclamationmark.triangle.fill", .red),
            (MergeBlockingKind.queueRejected, "Queue rejected", false, "exclamationmark.triangle.fill", .red),
            (MergeBlockingKind.mergeBlocked, "Merge blocked", false, "exclamationmark.triangle.fill", .red),
            (MergeBlockingKind.mergePaused, "Merge paused", false, "clock", .accentColor),
            // The engine sends this one with Boss as the next actor.
            (MergeBlockingKind.repairingChecks, "Fixing checks", false, "clock", .accentColor),
        ]

        for entry in cases {
            let state = WorkMergeBlockingState(
                kind: entry.kind,
                badgeLabel: entry.label,
                statusLine: "Status for \(entry.kind)",
                tooltip: "Tooltip for \(entry.kind)",
                nextActor: entry.kind == MergeBlockingKind.repairingChecks ? "boss" : nil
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

    func testStatusRowRendersWhenMergeBlockingStateIsPresent() throws {
        var task = try makeReviewTask(mergeBlockingPayload: [
            "kind": "queue_rejected_ci",
            "badge_label": "Queue rejected: CI",
            "status_line": "Merge queue rejected due to failing checks",
            "tooltip": "The merge queue evicted this pull request because required checks failed.",
        ])
        task.ciRequiredDetail = #"[{"name":"merge-group","conclusion":"FAILURE","surface":"merge_queue","pr_head_ci_state":"success"}]"#
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        let ci = try XCTUnwrap(snapshot.statuses.first { $0.id == .ci })
        let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
        XCTAssertEqual(ci.tone, .good)
        XCTAssertEqual(ci.summary, "CI: all required checks passed")
        XCTAssertEqual(
            ci.distinctBlocker?.text,
            "Merge queue: rejected due to failing merge-group checks"
        )
        XCTAssertEqual(merge.tone, .attention)
        XCTAssertEqual(merge.symbol, "nosign")
        XCTAssertEqual(merge.summary, "Merge: Merge queue rejected due to failing checks")
        XCTAssertEqual(
            merge.detail,
            "Dequeued: " + (task.mergeBlockingState?.tooltip ?? "")
                + "\nCurrent head checks passed on the pull request.\nmerge-group: FAILURE\nReview state unknown"
        )
        let row = WorkBoardCardStatusRow(statuses: snapshot.statuses)
        let host = NSHostingView(rootView: row)
        XCTAssertGreaterThan(host.fittingSize.width, 0)
        XCTAssertGreaterThan(host.fittingSize.height, 0)
    }

    func testLiveWorkerStatusOutranksMergeBlockingLine() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": MergeBlockingKind.conflict,
            "badge_label": "Conflict",
            "status_line": "Pull request has merge conflicts",
            "tooltip": "This pull request has merge conflicts with its base branch.",
        ])
        var context = WorkCardSnapshotContext(column: .review)
        context.liveStatus = "Next up"
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        XCTAssertEqual(snapshot.liveStatus, "Next up")
    }

    func testGenericWaitingYieldsToMergeBlockingLine() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": MergeBlockingKind.conflict,
            "badge_label": "Conflict",
            "status_line": "Pull request has merge conflicts; resolution waits for a merge request",
            "tooltip": "This pull request has merge conflicts with its base branch. Resolution waits until someone asks to merge.",
        ])
        var context = WorkCardSnapshotContext(column: .review)
        context.runtime = Self.mergeHandoffRuntime(reason: "conflict_deferred")
        context.liveStatus = "Waiting — review complete; waiting for checks and merge handling"
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        XCTAssertNil(snapshot.liveStatus)
    }

    func testMergeHandoffWaitCodesYieldToMergeBlockingLine() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": MergeBlockingKind.conflict,
            "badge_label": "Conflict",
            "status_line": "Pull request has merge conflicts",
            "tooltip": "This pull request has merge conflicts with its base branch.",
        ])
        for reason in ["review_complete", "conflict_deferred", "awaiting_merge"] {
            var context = WorkCardSnapshotContext(column: .review)
            context.runtime = Self.mergeHandoffRuntime(reason: reason)
            context.liveStatus = "Checks and merge handling own the next step"
            let snapshot = WorkCardSnapshot.build(task: task, context: context)
            XCTAssertNil(snapshot.liveStatus)
        }
    }

    func testNonHandoffWaitKeepsLiveStatusOverMergeBlockingLine() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": MergeBlockingKind.conflict,
            "badge_label": "Conflict",
            "status_line": "Pull request has merge conflicts",
            "tooltip": "This pull request has merge conflicts with its base branch.",
        ])
        var context = WorkCardSnapshotContext(column: .review)
        context.runtime = Self.mergeHandoffRuntime(reason: "pool_exhausted")
        context.liveStatus = "Queued — worker pool full"
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        XCTAssertEqual(snapshot.liveStatus, "Queued — worker pool full")
    }

    func testDoingResolvingShowsASingleChip() throws {
        let payload: [String: Any] = [
            "id": "task_mb_doing",
            "product_id": "prod_test",
            "kind": "chore",
            "name": "Ship PR",
            "description": "",
            "status": "blocked",
            "blocked_reason": "merge_conflict",
            "pr_url": "https://github.com/brianduff/flunge/pull/2143",
            "created_at": "2026-12-02T00:00:00Z",
            "updated_at": "2026-12-02T00:00:00Z",
            "merge_blocking_state": [
                "kind": MergeBlockingKind.resolvingConflict,
                "badge_label": "Resolving conflict",
                "status_line": "Resolving merge conflict",
                "tooltip": "Boss is resolving a merge conflict on this pull request.",
            ] as [String: Any],
        ]
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let doingTask = try XCTUnwrap(client.parseTask(payload))
        let snapshot = WorkCardSnapshot.build(task: doingTask, context: WorkCardSnapshotContext(column: .doing))
        XCTAssertTrue(snapshot.isResolvingConflicts)
        XCTAssertFalse(snapshot.showsResolvingConflictsBadge)
        XCTAssertEqual(snapshot.mergeBlockingState?.kind, MergeBlockingKind.resolvingConflict)
        let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
        XCTAssertEqual(merge.tone, .progress)
        XCTAssertEqual(merge.summary, "Merge: resolving conflicts")
    }

    func testDeferredConflictSnapshotShowsBadgeAndWaitingLine() throws {
        let task = try makeReviewTask(mergeBlockingPayload: [
            "kind": MergeBlockingKind.conflict,
            "badge_label": "Conflict",
            "status_line": "Pull request has merge conflicts; resolution waits for a merge request",
            "tooltip": "This pull request has merge conflicts with its base branch. Resolution waits until someone asks to merge.",
        ])
        var parsed = task
        parsed.prMergeableState = "conflicting"
        parsed.conflictResolutionDeferred = true
        let snapshot = WorkCardSnapshot.build(task: parsed, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(snapshot.mergeBlockingState?.kind, MergeBlockingKind.conflict)
        XCTAssertNil(snapshot.liveStatus)
        let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
        XCTAssertEqual(merge.tone, .pending)
        XCTAssertEqual(merge.symbol, "arrow.triangle.branch")
    }

    func testPlainCheckRepairDoesNotMentionAMergeQueue() throws {
        var task = try makeReviewTask(mergeBlockingPayload: [
            "kind": MergeBlockingKind.repairingChecks,
            "badge_label": "Fixing checks",
            "status_line": "Boss is repairing the failing checks",
            "tooltip": "Boss is repairing the failing checks. Your merge request stands.",
            "next_actor": "boss",
        ])
        task.ciRequiredState = "fail"
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        let merge = try XCTUnwrap(snapshot.statuses.first { $0.id == .merge })
        XCTAssertEqual(merge.summary, "Merge: repairing checks")
        XCTAssertEqual(merge.tone, .pending)
        XCTAssertFalse((merge.detail ?? "").lowercased().contains("queue"))
    }
}
