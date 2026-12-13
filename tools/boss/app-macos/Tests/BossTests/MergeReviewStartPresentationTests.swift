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

    private func status(_ task: WorkTask, _ kind: WorkCardStatus.Kind,
                        context: WorkCardSnapshotContext) -> WorkCardStatus {
        WorkCardSnapshot.build(task: task, context: context).statuses.first { $0.id == kind }!
    }
}
