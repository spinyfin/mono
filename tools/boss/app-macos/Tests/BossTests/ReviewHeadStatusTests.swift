import XCTest
@testable import Boss

@MainActor
final class ReviewHeadStatusTests: XCTestCase {
    func testNonBlockingFindingsDoNotSayClean() {
        for count in [0, 1, 4] {
            var card = task()
            card.aiReviewState = "reviewed_all_clear"
            card.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review", systemImage: "text.bubble", tooltip: "Review complete", findingCount: count)
            let review = status(card, .aiReview)
            if count == 0 {
                XCTAssertTrue(review.summary.contains("clean"))
            } else {
                XCTAssertEqual(review.summary, "AI review: \(count) non-blocking finding\(count == 1 ? "" : "s")")
                XCTAssertFalse(review.summary.contains("clean"))
            }
        }
    }

    func testUnscheduledReviewExplainsNextActionOnCard() {
        for skip: String? in ["skipped_cycle_cap", "skipped_noop", nil] {
            var card = task()
            card.aiReviewState = "review_not_required"
            card.aiReviewBadge = AIReviewBadgePresentation(
                label: "No review scheduled", systemImage: "minus.circle", tooltip: "Not reviewed", skipGateOutcome: skip)
            let snapshot = WorkCardSnapshot.build(task: card, context: .init(column: .review))
            XCTAssertTrue(snapshot.liveStatus?.contains("start review") == true)
            let review = status(card, .aiReview)
            XCTAssertNotNil(review.startAIReviewTarget)
            XCTAssertEqual(review.tone, skip == nil ? .neutral : .pending)
            let queued = WorkCardSnapshot.build(task: card, context: .init(column: .review, aiReviewStartQueued: true))
            XCTAssertNil(queued.liveStatus)
            card.aiReviewState = "review_queued"
            XCTAssertNil(WorkCardSnapshot.build(task: card, context: .init(column: .review)).liveStatus)
        }
    }

    private func task(id: String = "status-card", kind: String = "chore") -> WorkTask {
        WorkTask(id: id, productID: "fixture", projectID: nil, kind: kind,
                 name: "Card", description: "", status: "in_review", priority: "medium", ordinal: nil,
                 prURL: "https://github.com/example/repo/pull/42", deletedAt: nil,
                 createdAt: "2026-12-03", updatedAt: "2026-12-03")
    }

    private func status(_ task: WorkTask, _ kind: WorkCardStatus.Kind,
                        context: WorkCardSnapshotContext = .init(column: .review)) -> WorkCardStatus {
        WorkCardSnapshot.build(task: task, context: context).statuses.first { $0.id == kind }!
    }

}
