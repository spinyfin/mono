@testable import BossQuestionExplanation
import XCTest

final class StuckPlanQuestionTests: XCTestCase {
    private let choices = ["Use simpler approach", "Approve as-is", "Send back"]
    private let cause = "Why the plan is stuck: Proving every path ran needs counters."
    private let history = "Across reviews: The plan grew while findings stayed open."
    private let cost = "Is the requirement worth its cost? Not at this price."
    private let approach = """
    Simpler approach: Use the records the service already keeps.
    Tradeoff: Nothing proves a path ran.
    Requirement to drop: Proof of execution.
    """
    private let effects = """
    Use simpler approach:
    Sends that approach to the design worker.
    Approve as-is:
    Accepts the current plan.
    Send back:
    Resumes design revision.
    """
    private let details = """
    Details:
    Open findings:
    - Counts are lost on restart.
      > A second line of the same finding.
    - The host cannot write the table.
    """
    private let cutOff = "The plan is stuck: Proving every path ran needs cou… How should it proceed?"

    private func card(_ alternative: String, recommendation: String, effects: String? = nil) -> String {
        "Context:\n\(cause)\n\(history)\n\(cost)\n\(alternative)\n\n\(effects ?? self.effects)\n"
            + "Recommendation:\n\(recommendation)\n\(details)"
    }

    func testShortVersionsLeadAndEveryPassageStaysBelow() throws {
        let headline = "The plan is stuck. Counting rules keep failing review. How should it proceed?"
        let value = try XCTUnwrap(StuckPlanQuestion(
            questionText: headline,
            explanation: card(
                approach,
                recommendation: "I recommend Use simpler approach.\nWhy: It drops the counters.\nWhat you give up: Proof."
            ),
            choices: choices
        ))

        XCTAssertEqual(value.headline, headline)
        XCTAssertEqual(value.recommended, "Use simpler approach")
        XCTAssertEqual(value.why, "It drops the counters.")
        XCTAssertEqual(value.givesUp, "Proof.")
        XCTAssertEqual(
            value.passages.map(\.kind),
            [.cause, .history, .cost, .approach, .tradeoff, .droppedRequirement, .findings]
        )
        XCTAssertEqual(value.passages.filter(\.startsCollapsed).map(\.kind), [.history, .cost, .findings])
        XCTAssertEqual(value.passages.last?.heading, "Open findings (2)")
        XCTAssertTrue(try XCTUnwrap(value.passages.last).text.contains("> A second line of the same finding."))
        XCTAssertNil(value.otherDetails)
        XCTAssertEqual(value.choiceEffects.map(\.choice), choices)
    }

    func testAWaitingCardNeverShowsItsCutOffHeadlineAndRepeatsNothing() throws {
        let value = try XCTUnwrap(StuckPlanQuestion(
            questionText: cutOff,
            explanation: card(approach, recommendation: "I recommend Use simpler approach."),
            choices: choices
        ))

        XCTAssertEqual(value.headline, StuckPlanQuestion.genericHeadline)
        XCTAssertEqual(value.why, "Use the records the service already keeps.")
        XCTAssertEqual(value.givesUp, "Nothing proves a path ran.")
        XCTAssertEqual(
            value.passages.map(\.kind),
            [.cause, .history, .cost, .droppedRequirement, .findings]
        )
    }

    func testNoSimplerApproachLeadsWithTheReason() throws {
        let value = try XCTUnwrap(StuckPlanQuestion(
            questionText: cutOff,
            explanation: card(
                "No better approach proposed: Nothing smaller meets the requirement.",
                recommendation: "I recommend Send back.",
                effects: "Approve as-is:\nAccepts the plan.\nSend back:\nResumes design revision."
            ),
            choices: ["Approve as-is", "Send back"]
        ))

        XCTAssertEqual(value.recommended, "Send back")
        XCTAssertEqual(value.why, "Nothing smaller meets the requirement.")
        XCTAssertNil(value.givesUp)
        XCTAssertFalse(value.passages.contains { $0.kind == .noApproach })
    }

    func testAFinishedDesignSaysWhyTheApproachCannotBeApplied() throws {
        let value = try XCTUnwrap(StuckPlanQuestion(
            questionText: cutOff,
            explanation: card(
                approach + "\nThis cannot be applied from this card because the design is finished.",
                recommendation: "I recommend Send back.",
                effects: "Approve as-is:\nAccepts the plan.\nSend back:\nLeaves the design finished."
            ),
            choices: ["Approve as-is", "Send back"]
        ))

        XCTAssertTrue(try XCTUnwrap(value.why).contains("design is finished"))
        XCTAssertEqual(
            value.passages.map(\.kind),
            [.cause, .history, .cost, .approach, .tradeoff, .droppedRequirement, .findings]
        )
        XCTAssertEqual(value.passages.first { $0.kind == .droppedRequirement }?.text, "Proof of execution.")
    }

    func testPassageLinesAreKeptEvenWhenOneStartsLikeAnEarlierLabel() throws {
        let value = try XCTUnwrap(StuckPlanQuestion(
            questionText: cutOff,
            explanation: card(
                approach + "\nAcross reviews: still part of the requirement.",
                recommendation: "I recommend Use simpler approach."
            ),
            choices: choices
        ))

        XCTAssertEqual(
            value.passages.first { $0.kind == .droppedRequirement }?.text,
            "Proof of execution.\nAcross reviews: still part of the requirement."
        )
    }

    func testOtherQuestionsAreLeftAlone() {
        let explanation = """
        Context:
        Which rollout should the migration use?
        Recommendation:
        I recommend Gradual.
        """
        XCTAssertNil(StuckPlanQuestion(
            questionText: "Which rollout?", explanation: explanation, choices: ["Gradual", "All at once"]
        ))
    }
}
