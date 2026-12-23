import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// A "not yet" question (`yes_no_wait`): No creates a task only a person
/// completes and the work waits for it. The card and the full question
/// must say so and name that task before anyone clicks.
@MainActor
final class OperatorQuestionHumanGateTests: XCTestCase {
    private let width: CGFloat = 320
    private let gateName = "Sign the vendor contract"
    private let gateBrief = "Legal must countersign the vendor contract before the integration can go live."

    func testParseKeepsTheGateTheNoAnswerCreates() throws {
        let question = try XCTUnwrap(OperatorQuestion.parse(wire(kind: "yes_no_wait")))
        XCTAssertEqual(question.answerType, .yesNoWait)
        XCTAssertEqual(
            question.prerequisiteTask,
            PrerequisiteTaskProposal(name: gateName, brief: gateBrief, confirmedByPerson: true)
        )
        XCTAssertNil(question.optionLabels, "the explanation keeps its Yes:/No: sections")

        let projected = OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil)
        XCTAssertEqual(projected.personConfirmation?.name, gateName)
        // Answering is the ordinary yes/no wire object; the engine decides what No does.
        XCTAssertEqual(OperatorAnswer.yesNo(false).wirePayload["kind"] as? String, "yes_no")
    }

    func testParseDropsAGateWithNothingToNameAndLeavesOtherProposalsAlone() throws {
        var missingName = wire(kind: "yes_no_wait")
        missingName["answer_type"] = ["kind": "yes_no_wait", "brief": gateBrief] as [String: Any]
        XCTAssertNil(OperatorQuestion.parse(missingName), "an unnamed gate falls back to the plain blocked card")

        let proposal = try XCTUnwrap(OperatorQuestion.parse(wire(kind: "create_prerequisite_task")))
        XCTAssertEqual(proposal.prerequisiteTask?.confirmedByPerson, false)
        XCTAssertNil(OperatorQuestionPresentation(question: proposal, answerInFlight: false, errorMessage: nil).personConfirmation)
    }

    func testCardNamesTheGateAndMarksTheWaitingNoAsRecommended() throws {
        let gated = try presentation(kind: "yes_no_wait")
        let plain = try presentation(kind: "yes_no")
        AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(card(gated))
            let note = AccessibilityTestHelpers.findIdentifier("operator-question-person-confirmation", in: host)
            XCTAssertNotNil(note, "the card must say that No creates a task for a person")
            let noteText = note.flatMap { AccessibilityTestHelpers.label(of: $0) } ?? ""
            XCTAssertTrue(noteText.contains("No creates a task for a person"))
            XCTAssertTrue(noteText.contains(gateName), "the card must name the gate task: \(noteText)")

            let no = AccessibilityTestHelpers.findIdentifier("operator-question-no", in: host)
            let noLabel = no.flatMap { AccessibilityTestHelpers.label(of: $0) } ?? ""
            XCTAssertTrue(noLabel.contains("No, wait"), "No must say it waits: \(noLabel)")
            XCTAssertTrue(noLabel.contains("Recommended"), "the recommendation still marks No: \(noLabel)")

            let plainHost = hosted(card(plain))
            XCTAssertNil(AccessibilityTestHelpers.findIdentifier("operator-question-person-confirmation", in: plainHost))
            let plainNo = AccessibilityTestHelpers.findIdentifier("operator-question-no", in: plainHost)
            let plainLabel = plainNo.flatMap { AccessibilityTestHelpers.label(of: $0) } ?? ""
            XCTAssertFalse(plainLabel.contains("No, wait"))
            withExtendedLifetime((host, plainHost)) {}
        }
    }

    func testFullQuestionShowsConfirmationWithoutDuplicateDetails() throws {
        let gated = try presentation(kind: "yes_no_wait")
        var proposal = gated
        proposal.prerequisiteTask?.confirmedByPerson = false
        let size = CGSize(width: 560, height: 720)
        let heading = "proposed task"
        AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(OperatorQuestionFullView(question: gated, detailsExpanded: true), size: size)
            let gatedTexts = texts(in: host)
            XCTAssertFalse(gatedTexts.contains { $0.lowercased() == heading })
            XCTAssertFalse(gatedTexts.contains { $0.lowercased() == "task created if you answer no" })
            XCTAssertFalse(gatedTexts.contains { $0.lowercased() == "what the person needs to do" })
            // The confirmation embeds the name and keeps the brief outside Details.
            XCTAssertTrue(gatedTexts.contains { $0.contains(gateName) }, "The confirmation must name the gate: \(gatedTexts)")
            XCTAssertTrue(gatedTexts.contains { $0.contains(gateBrief) }, "The confirmation must show the brief: \(gatedTexts)")

            let proposalHost = hosted(OperatorQuestionFullView(question: proposal, detailsExpanded: true), size: size)
            XCTAssertTrue(texts(in: proposalHost).contains { $0.lowercased() == heading })
            withExtendedLifetime((host, proposalHost)) {}
        }
    }

    private func texts<Content: View>(in host: NSHostingView<Content>) -> [String] {
        var found: [String] = []
        AccessibilityTestHelpers.walk(host) { node in
            if let label = AccessibilityTestHelpers.label(of: node) { found.append(label) }
            if let value = AccessibilityTestHelpers.value(of: node) as? String { found.append(value) }
        }
        return found
    }

    // MARK: - Fixtures

    private func wire(kind: String) -> [String: Any] {
        [
            "id": "oq_gate",
            "text": "Can the integration go live now?",
            "answer_type": ["kind": kind, "name": gateName, "brief": gateBrief] as [String: Any],
            "explanation": """
            Context:
            The integration is ready but the vendor contract is unsigned.
            Yes:
            The worker ships the integration now.
            No:
            A task for a person to sign the contract is created and this work waits for it.
            Recommendation:
            I recommend No because the contract must be signed first.
            """,
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ]
    }

    private func presentation(kind: String) throws -> OperatorQuestionPresentation {
        let question = try XCTUnwrap(OperatorQuestion.parse(wire(kind: kind)))
        return OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil)
    }

    private func card(_ presentation: OperatorQuestionPresentation) -> some View {
        WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation))
            .padding(12)
            .frame(width: width)
    }

    private func hosted<Content: View>(_ view: Content, size: CGSize? = nil) -> NSHostingView<Content> {
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: size?.width ?? width, height: size?.height ?? 600)
        host.layoutSubtreeIfNeeded()
        return host
    }
}
