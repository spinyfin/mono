import XCTest
@testable import Boss

final class ForwardedQuestionTests: XCTestCase {
    func testForwardedRewriteKeepsRawReportOutOfPrimaryStoppedReason() throws {
        let provenance = try XCTUnwrap(OperatorQuestionProvenance.parse([
            "gatekeeper_event_id": "forward-event", "origin": "rewritten", "forwarded_rewrite": true,
            "decision_summary": "Internal audit reason",
            "original_question": ["text": "Original question", "explanation": "Original explanation",
                                  "run_summary": "Raw worker report"]
        ]))
        var question = OperatorQuestionPresentation(
            questionID: "oq_incomplete_forward", text: "Which approach should we use?",
            explanation: "Context:\nThe current approach interrupts running commands.\nRecommendation:\nEdit the brief.",
            askedAt: "", answerInFlight: false, errorMessage: nil, runSummary: "Raw worker report",
            provenance: provenance)
        XCTAssertNil(question.stoppedReason)
        XCTAssertEqual(question.provenance?.originalQuestion?.runSummary, "Raw worker report")
        XCTAssertEqual(question.provenance?.decisionSummary, "Internal audit reason")
        question.provenance?.forwardedRewrite = false
        XCTAssertEqual(question.stoppedReason, "Raw worker report")
    }

    func testOlderEnginePayloadKeepsLegacyRendering() throws {
        let provenance = try XCTUnwrap(OperatorQuestionProvenance.parse([
            "gatekeeper_event_id": "forward-event", "origin": "rewritten"
        ]))
        XCTAssertFalse(provenance.forwardedRewrite)
    }
}
