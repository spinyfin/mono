import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class MergeReviewStartPresentationTests: XCTestCase {
    func testFocusModeMergeReviewShowsPendingAndFailureWithoutSkipGate() {
        var card = WorkTask(id: "focus-review", productID: "fixture", projectID: nil, kind: "chore",
                            name: "Review", description: "", status: "in_review", priority: "medium", ordinal: nil,
                            prURL: "https://github.com/example/repo/pull/42", deletedAt: nil,
                            createdAt: "2026-12-12", updatedAt: "2026-12-12")
        card.aiReviewState = "not_reviewed"
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: waiting for AI review",
            "detail": "Start AI review outside the focus set.",
            "tone": "attention", "next_actor": "human",
            "next_step": "Waiting on you.", "action": "start_review",
        ])
        let handlers = WorkMergeActionHandlers(startReview: {})
        let pending = status(card, .merge, context: .init(column: .review, aiReviewStartInFlight: true))
        XCTAssertTrue(pending.startAIReviewPending)
        XCTAssertNil(pending.startAIReviewError)
        XCTAssertEqual(WorkCardMergeNextStep.offeredButton(status: pending, handlers: handlers)?.title, "Starting review…")

        let error = "Could not start review: this pull request is closed."
        let failed = status(card, .merge, context: .init(column: .review, aiReviewStartError: error))
        XCTAssertFalse(failed.startAIReviewPending)
        XCTAssertEqual(failed.startAIReviewError, error)
        XCTAssertEqual(WorkCardMergeNextStep.offeredButton(status: failed, handlers: handlers)?.title,
                       WorkMergePopoverAction.startReview.buttonTitle)
        func height(_ value: WorkCardStatus) -> CGFloat {
            let host = NSHostingView(rootView: WorkCardMergeNextStep(status: value, handlers: handlers))
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            host.layoutSubtreeIfNeeded()
            return host.fittingSize.height
        }
        var ready = failed
        ready.startAIReviewError = nil
        XCTAssertGreaterThan(height(failed), height(ready))

        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: waiting for checks", "detail": "Waiting.", "tone": "progress",
        ])
        let unrelated = status(card, .merge, context: .init(column: .review, aiReviewStartInFlight: true,
                                                          aiReviewStartError: error))
        XCTAssertFalse(unrelated.startAIReviewPending)
        XCTAssertNil(unrelated.startAIReviewError)
    }

    func testWiredMergePopoverHandlersKeepStartReviewOpen() {
        var dismissed = false
        var started = 0
        var requested = 0
        let handlers = WorkMergeActionHandlers(
            startReview: { started += 1 },
            requestMerge: { requested += 1 }
        ).preceded { dismissed = true }

        var card = WorkTask(id: "wired-review", productID: "fixture", projectID: nil, kind: "chore",
                            name: "Review", description: "", status: "in_review", priority: "medium", ordinal: nil,
                            prURL: "https://github.com/example/repo/pull/42", deletedAt: nil,
                            createdAt: "2026-12-12", updatedAt: "2026-12-12")
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: waiting for AI review",
            "detail": "Start AI review.",
            "tone": "attention", "next_actor": "human",
            "next_step": "Waiting on you.", "action": "start_review",
        ])
        let ready = status(card, .merge, context: .init(column: .review))
        let start = WorkCardMergeNextStep.offeredButton(status: ready, handlers: handlers)
        XCTAssertEqual(start?.title, WorkMergePopoverAction.startReview.buttonTitle)
        start?.handler()
        XCTAssertEqual(started, 1)
        XCTAssertFalse(dismissed)

        let pending = status(card, .merge, context: .init(column: .review, aiReviewStartInFlight: true))
        let pendingHost = NSHostingView(rootView: WorkCardStatusPopoverContent(
            status: pending, mergeActions: handlers
        ))
        pendingHost.frame = NSRect(origin: .zero, size: pendingHost.fittingSize)
        pendingHost.layoutSubtreeIfNeeded()
        XCTAssertEqual(
            WorkCardMergeNextStep.offeredButton(status: pending, handlers: handlers)?.title,
            "Starting review…"
        )
        XCTAssertGreaterThan(pendingHost.fittingSize.height, 0)

        let error = "Could not start review: this pull request is closed."
        let failed = status(card, .merge, context: .init(column: .review, aiReviewStartError: error))
        let failedHost = NSHostingView(rootView: WorkCardStatusPopoverContent(
            status: failed, mergeActions: handlers
        ))
        failedHost.frame = NSRect(origin: .zero, size: failedHost.fittingSize)
        failedHost.layoutSubtreeIfNeeded()
        XCTAssertEqual(failed.startAIReviewError, error)
        XCTAssertGreaterThan(failedHost.fittingSize.height, 0)

        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: review needed", "detail": "Review these changes.",
            "tone": "attention", "next_actor": "human",
            "next_step": "Waiting on you.", "action": "request_merge",
        ])
        let merge = status(card, .merge, context: .init(column: .review))
        WorkCardMergeNextStep.offeredButton(status: merge, handlers: handlers)?.handler()
        XCTAssertEqual(requested, 1)
        XCTAssertTrue(dismissed)
    }

    private func status(_ task: WorkTask, _ kind: WorkCardStatus.Kind,
                        context: WorkCardSnapshotContext) -> WorkCardStatus {
        WorkCardSnapshot.build(task: task, context: context).statuses.first { $0.id == kind }!
    }
}
