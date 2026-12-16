import XCTest
@testable import Boss

@MainActor
final class MergeOutcomeReviewerTests: XCTestCase {
    func testEngineMergeOutcomeSurvivesActiveBackgroundReview() {
        for review in ["queued", "evaluating"] {
            for (summary, tone, actor, step, action) in [
                ("Merge: could not pause", "attention", "human", "Waiting on you.", "open_pull_request"),
                ("Merge: merged", "good", "", "", ""),
            ] {
                var card = WorkTask(
                    id: "card", productID: "product", projectID: nil, kind: "chore",
                    name: "Change", description: "", status: "in_review", priority: "medium", ordinal: nil,
                    prURL: "https://github.com/example/repo/pull/42", deletedAt: nil, createdAt: "", updatedAt: ""
                )
                card.backgroundReviewState = review
                card.mergePopoverStatus = WorkMergePopoverStatus.parse([
                    "summary": summary, "detail": "Current merge outcome", "tone": tone,
                    "next_actor": actor, "next_step": step, "action": action,
                ])
                if actor.isEmpty {
                    card.mergePopoverStatus?.nextActor = nil
                    card.mergePopoverStatus?.nextStep = nil
                    card.mergePopoverStatus?.action = nil
                }
                let merge = WorkCardSnapshot.build(task: card, context: .init(column: .review))
                    .statuses.first { $0.id == .merge }!
                XCTAssertEqual(merge.nextStep, card.mergePopoverStatus?.nextStep)
                XCTAssertEqual(merge.waitsOnPerson, actor == "human")
                XCTAssertEqual(merge.summary, summary)
                XCTAssertEqual(merge.mergeAction, actor == "human" ? .openPullRequest : nil)
            }
        }
    }
}
