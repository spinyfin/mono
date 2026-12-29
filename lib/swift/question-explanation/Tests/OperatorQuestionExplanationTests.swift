import BossQuestionExplanation
import XCTest

final class OperatorQuestionExplanationTests: XCTestCase {
    private let plain = """
    Context:
    Edits can be lost when the connection drops.
    Yes:
    Resend only actions that never left. Smaller change.
    No:
    Keep work blocked pending duplicate detection. Bigger change.
    Recommendation:
    I recommend Yes to avoid double actions.
    """

    func testPlainDecisionWithoutDetails() throws {
        let value = try XCTUnwrap(OperatorQuestionExplanation(plain))
        XCTAssertEqual(value.context, "Edits can be lost when the connection drops.")
        XCTAssertEqual(value.yes, "Resend only actions that never left. Smaller change.")
        XCTAssertEqual(value.no, "Keep work blocked pending duplicate detection. Bigger change.")
        XCTAssertEqual(value.recommendation, "I recommend Yes to avoid double actions.")
        XCTAssertNil(value.details)
    }

    func testTechnicalEvidenceIsPreservedIncludingHeadingsAndLongText() throws {
        let evidence = "EngineClient.swift\nhttps://example.com/evidence\nYes:\n" + String(repeating: "evidence\n", count: 500) + "end"
        let value = try XCTUnwrap(OperatorQuestionExplanation(plain + "\nDetails:\n" + evidence))
        XCTAssertEqual(value.details, evidence)
        XCTAssertFalse(value.context.contains("EngineClient"))
        XCTAssertFalse(try XCTUnwrap(value.no).contains("example.com"))
    }

    func testIncompleteOrLegacyTextFallsBackToVerbatimPresentation() {
        for text in [
            "", "Legacy explanation with EngineClient.swift and a link",
            "Context:\nOnly context", plain.replacingOccurrences(of: "Yes:\n", with: ""),
            plain.replacingOccurrences(of: "Yes:", with: "No:"),
            "Unlabeled evidence must not disappear\n" + plain,
            plain.replacingOccurrences(of: "I recommend Yes to avoid double actions.", with: ""),
        ] {
            XCTAssertNil(OperatorQuestionExplanation(text), text)
        }
    }

    func testIndentedLabelsAndWindowsNewlines() throws {
        let text = plain.replacingOccurrences(of: "\n", with: "\r\n  ")
        XCTAssertEqual(try XCTUnwrap(OperatorQuestionExplanation(text)).yes,
                       "Resend only actions that never left. Smaller change.")
    }

    func testMultipleChoiceShapeHasNoYesNoSections() throws {
        let choice = "Context:\nPick a rollout.\nRecommendation:\nGradual, to limit risk."
        let value = try XCTUnwrap(OperatorQuestionExplanation(choice))
        XCTAssertEqual(value.context, "Pick a rollout.")
        XCTAssertNil(value.yes)
        XCTAssertNil(value.no)
        XCTAssertEqual(value.recommendation, "Gradual, to limit risk.")
        XCTAssertNil(value.details)
        let withDetails = try XCTUnwrap(OperatorQuestionExplanation(choice + "\nDetails:\nYes:\nverbatim"))
        XCTAssertEqual(withDetails.details, "Yes:\nverbatim")
        XCTAssertNil(OperatorQuestionExplanation("Context:\nPick.\nRecommendation:\n"))
        XCTAssertNil(OperatorQuestionExplanation("Context:\nPick.\nYes:\nA\nRecommendation:\nB"))
    }

    private let named = """
    Context:
    The change is 48 files against a limit of 30.
    Split:
    Land the first PR, then finish the rest.
    Bypass limit:
    Keep one PR with a one-time exception.
    Recommendation:
    I recommend Bypass limit because the change is one unit.
    """

    func testSectionsAreNamedForTheEnginesOptionLabels() throws {
        let value = try XCTUnwrap(OperatorQuestionExplanation(named, yesLabel: "Split", noLabel: "Bypass limit"))
        XCTAssertEqual(value.yes, "Land the first PR, then finish the rest.")
        XCTAssertEqual(value.no, "Keep one PR with a one-time exception.")
        XCTAssertEqual(value.yesLabel, "Split")
        XCTAssertEqual(value.noLabel, "Bypass limit")
        XCTAssertEqual(value.recommendation, "I recommend Bypass limit because the change is one unit.")
        // Without the engine's names, the named sections are not Yes/No sections.
        XCTAssertNil(try XCTUnwrap(OperatorQuestionExplanation(named)).yes)
        let withDetails = try XCTUnwrap(OperatorQuestionExplanation(
            named + "\nDetails:\nBypass limit:\nverbatim", yesLabel: "Split", noLabel: "Bypass limit"
        ))
        XCTAssertEqual(withDetails.details, "Bypass limit:\nverbatim")
    }

    func testAnExplanationWrittenBeforeOptionsWereNamedStillReadsOnALabelledQuestion() throws {
        let value = try XCTUnwrap(OperatorQuestionExplanation(plain, yesLabel: "Split", noLabel: "Bypass limit"))
        XCTAssertEqual(value.yesLabel, "Yes")
        XCTAssertEqual(value.noLabel, "No")
        XCTAssertEqual(value.yes, "Resend only actions that never left. Smaller change.")
        XCTAssertEqual(try XCTUnwrap(OperatorQuestionExplanation(plain)).yesLabel, "Yes")
    }

    func testChoiceConsequencesParseInButtonOrder() throws {
        let choices = ["Renew token", "Use another host"]
        let text = "Context:\nBuilds are blocked.\nRenew token:\nResume builds on this host.\nUse another host:\nMove waiting builds to the spare.\nRecommendation:\nRenew the token.\nDetails:\nRenew token:\nVerbatim evidence."
        let explanation = try XCTUnwrap(OperatorQuestionExplanation(text, choices: choices))
        XCTAssertEqual(explanation.consequences.map(\.label), choices)
        XCTAssertEqual(explanation.consequences.map(\.text), ["Resume builds on this host.", "Move waiting builds to the spare."])
        XCTAssertEqual(explanation.details, "Renew token:\nVerbatim evidence.")
        XCTAssertNil(OperatorQuestionExplanation(text, choices: choices.reversed()))
        XCTAssertNil(OperatorQuestionExplanation(text.replacingOccurrences(of: "Move waiting builds to the spare.", with: ""), choices: choices))
        XCTAssertNotNil(OperatorQuestionExplanation("Context:\nOld card.\nRecommendation:\nChoose a host.", choices: choices))
    }

    func testRecommendedOptionIsTheOneTheRecommendationNames() throws {
        func explanation(_ recommendation: String) throws -> OperatorQuestionExplanation {
            try XCTUnwrap(OperatorQuestionExplanation(
                "Context:\nC.\nYes:\nA.\nNo:\nB.\nRecommendation:\n\(recommendation)"
            ))
        }
        XCTAssertEqual(try explanation("I recommend Yes because it avoids duplicates.").recommendedOption(among: ["Yes", "No"]), "Yes")
        XCTAssertEqual(try explanation("No, keep it blocked.").recommendedOption(among: ["Yes", "No"]), "No")
        XCTAssertNil(try explanation("Nothing here names an option.").recommendedOption(among: ["Yes", "No"]))
        XCTAssertNil(try explanation("Yesterday it worked.").recommendedOption(among: ["Yes", "No"]))
        XCTAssertEqual(
            try explanation("I recommend Bypass limit because it is one unit.").recommendedOption(among: ["Split", "Bypass limit"]),
            "Bypass limit"
        )
    }
}
