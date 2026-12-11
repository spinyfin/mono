import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class FindingDecisionRenderTests: XCTestCase {
    func testEveryPartAndExactRecommendationAreParsed() throws {
        let explanation = try XCTUnwrap(FindingDecisionExplanation(
            BossOperatorQuestionCapture.scopeExample, choices: BossOperatorQuestionCapture.scopeChoices
        ))
        XCTAssertEqual(explanation.parts.count, 4)
        XCTAssertTrue(explanation.parts.allSatisfy { !$0.isEmpty })
        XCTAssertEqual(explanation.choice, "Out of scope: drop")
        XCTAssertTrue(explanation.reason.contains("does not justify"))
        XCTAssertTrue(explanation.details?.contains("prioritize_conflict_revision") == true)
        XCTAssertFalse(explanation.parts.joined().contains("prioritize_conflict_revision"))
        for heading in FindingDecisionExplanation.headings {
            XCTAssertNil(FindingDecisionExplanation(
                BossOperatorQuestionCapture.scopeExample.replacingOccurrences(of: heading + ":", with: ""),
                choices: BossOperatorQuestionCapture.scopeChoices
            ), heading)
        }
    }

    func testRecommendationHighlightRendersWithoutSelectingAnAnswer() throws {
        let recommendation = try XCTUnwrap(FindingDecisionExplanation(
            BossOperatorQuestionCapture.scopeExample, choices: BossOperatorQuestionCapture.scopeChoices
        ))
        try AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(
                OperatorQuestionItemChoiceButtons(
                    itemID: "old-links",
                    choices: BossOperatorQuestionCapture.scopeChoices,
                    selection: nil,
                    recommendation: recommendation,
                    onSelect: { _ in }
                ),
                size: CGSize(width: 460, height: 400)
            )
            let recommended = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("operator-question-item-old-links-choice-1", in: host)
            )
            XCTAssertFalse(
                AccessibilityTestHelpers.isSelected(recommended),
                "The recommended option must not be treated as the user's selected answer"
            )
        }
        let plain = try render(OperatorQuestionItemChoiceButtons(
            itemID: "old-links", choices: BossOperatorQuestionCapture.scopeChoices, selection: nil, onSelect: { _ in }
        ))
        let highlighted = try render(OperatorQuestionItemChoiceButtons(
            itemID: "old-links", choices: BossOperatorQuestionCapture.scopeChoices, selection: nil,
            recommendation: recommendation, onSelect: { _ in }
        ))
        XCTAssertNotEqual(plain, highlighted, "The recommended button must have a visible highlight and badge")
        let before = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: false))))
        let after = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: true))))
        XCTAssertNotEqual(before, after, "The recommended option must be marked on the card")
    }

    func testPreparingNoteKeepsAnswerControls() throws {
        AccessibilityTestHelpers.withAccessibilityTree {
            var presentation = BossOperatorQuestionCapture.confirmationExampleQuestion(after: false)
            presentation.preparing = true
            let host = hosted(
                WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)),
                size: CGSize(width: 460, height: 900)
            )
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("operator-question-preparing", in: host))
            XCTAssertNotNil(
                AccessibilityTestHelpers.findIdentifier("operator-question-choice-0", in: host),
                "Answer controls must stay visible while the explanation is preparing"
            )
        }
    }

    func testConfirmationCardShowsTheQuestionHeadline() throws {
        AccessibilityTestHelpers.withAccessibilityTree {
            let presentation = BossOperatorQuestionCapture.confirmationExampleQuestion(after: true)
            XCTAssertNotNil(FindingDecisionExplanation(presentation.explanation, choices: presentation.choices))
            let host = hosted(
                WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)),
                size: CGSize(width: 460, height: 1100)
            )
            XCTAssertNotNil(
                AccessibilityTestHelpers.findIdentifier("operator-question-text", in: host),
                "The confirmation headline must stay visible on the card"
            )
        }
    }

    func testPerFindingQuestionIsTheCardHeadline() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(
                WorkBoardCardOperatorQuestion(
                    slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: true))
                ),
                size: CGSize(width: 460, height: 1100)
            )
            let itemQuestion = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("operator-question-item-label-old-links", in: host),
                "The per-finding question must render on the card"
            )
            XCTAssertTrue(
                AccessibilityTestHelpers.isHeading(itemQuestion),
                "The per-finding question must be the heading, not caption text under the card title"
            )
            XCTAssertNotNil(
                AccessibilityTestHelpers.findIdentifier("operator-question-text", in: host),
                "The generic card prompt stays as supporting context"
            )
        }
        try AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(
                WorkBoardCardOperatorQuestion(
                    slice: .init(presentation: BossOperatorQuestionCapture.scopeDispositionTwoFindingQuestion())
                ),
                size: CGSize(width: 460, height: 1400)
            )
            let first = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("operator-question-item-label-C2", in: host))
            let second = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("operator-question-item-label-C3", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.isHeading(first), "Each finding's question must be a heading")
            XCTAssertTrue(AccessibilityTestHelpers.isHeading(second), "Each finding's question must be a heading")
        }
    }

    func testItemRowKeepsFileLinkWithStructuredExplanation() throws {
        AccessibilityTestHelpers.withAccessibilityTree {
            let item = OperatorChoiceItem(
                id: "old-links",
                label: "Clean up the old revision order?",
                file: "tools/boss/engine/work-db/src/revision_helpers.rs",
                detail: BossOperatorQuestionCapture.scopeExample
            )
            let subject = OperatorQuestionSubject(
                prNumber: 4253,
                prURL: "https://github.com/spinyfin/mono/pull/4253"
            )
            let host = hosted(
                OperatorQuestionItemRow(
                    item: item,
                    subject: subject,
                    choices: BossOperatorQuestionCapture.scopeChoices
                ),
                size: CGSize(width: 460, height: 900)
            )
            XCTAssertNotNil(
                AccessibilityTestHelpers.findIdentifier("operator-question-item-file-old-links", in: host),
                "The file link must remain visible when a structured explanation parses"
            )
        }
    }

    func testRecommendationChoiceAndReasonAreTrimmed() throws {
        let padded = BossOperatorQuestionCapture.scopeExample.replacingOccurrences(
            of: "Recommendation:\nOut of scope: drop\n",
            with: "Recommendation:\nOut of scope: drop   \n\n  "
        )
        let explanation = try XCTUnwrap(FindingDecisionExplanation(
            padded, choices: BossOperatorQuestionCapture.scopeChoices
        ))
        XCTAssertEqual(explanation.choice, "Out of scope: drop")
        XCTAssertFalse(explanation.reason.hasPrefix("\n"))
        XCTAssertFalse(explanation.reason.hasPrefix(" "))
        XCTAssertTrue(explanation.reason.hasPrefix("A short-lived ordering difference"))
    }

    func testUnmatchedRecommendationChoiceFallsBackToLegacy() {
        let unmatched = BossOperatorQuestionCapture.scopeExample.replacingOccurrences(
            of: "Out of scope: drop",
            with: "Ignore this finding"
        )
        XCTAssertNil(
            FindingDecisionExplanation(unmatched, choices: BossOperatorQuestionCapture.scopeChoices),
            "An unrecognized recommendation choice must fall back to the legacy renderer"
        )
    }

    func testPreparingFlagParsingAndDefaultAbsence() throws {
        var payload: [String: Any] = [
            "id": "q-1",
            "text": "Keep this finding out of the PR?",
            "answer_type": [
                "kind": "multiple_choice",
                "choices": BossOperatorQuestionCapture.confirmationChoices
            ],
            "explanation": "Plain explanation.",
            "asked_at": "2026-12-04T12:00:00Z"
        ]
        let withoutPreparing = try XCTUnwrap(OperatorQuestion.parse(payload))
        XCTAssertFalse(withoutPreparing.preparing)

        payload["preparing"] = true
        let withPreparing = try XCTUnwrap(OperatorQuestion.parse(payload))
        XCTAssertTrue(withPreparing.preparing)

        AccessibilityTestHelpers.withAccessibilityTree {
            let presentation = OperatorQuestionPresentation(
                question: withoutPreparing, answerInFlight: false, errorMessage: nil
            )
            let host = hosted(
                WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)),
                size: CGSize(width: 460, height: 600)
            )
            XCTAssertNil(
                AccessibilityTestHelpers.findIdentifier("operator-question-preparing", in: host),
                "The preparing note must be absent by default when preparing is omitted"
            )
        }
    }

    // MARK: Card summary and full-question view

    func testSummaryTextNeverShowsMarkdownSyntax() {
        let raw = "- **Ended-request early return hiding other states (high):** the `retry` path skips cleanup"
        let plain = OperatorQuestionSummaryText.plain(raw)
        XCTAssertEqual(plain, "Ended-request early return hiding other states (high): the retry path skips cleanup")
        for marker in ["**", "`", "- "] {
            XCTAssertFalse(plain.contains(marker), "summary must not contain \(marker)")
        }
        XCTAssertEqual(OperatorQuestionSummaryText.plain("## Heading\n> quoted\n1. first"), "Heading quoted first")
        XCTAssertEqual(OperatorQuestionSummaryText.plain("Keep this out of the PR?"), "Keep this out of the PR?")
        let bold = OperatorQuestionSummaryText.attributed("Is **this** done?")
        XCTAssertTrue(bold.runs.contains { $0.inlinePresentationIntent?.contains(.stronglyEmphasized) == true })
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

    /// The card shows the question and buttons only: a very long explanation
    /// must not make it taller.
    func testCardIgnoresTheLengthOfTheExplanation() {
        func height(_ presentation: OperatorQuestionPresentation) -> CGFloat {
            let host = NSHostingView(rootView: WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)).frame(width: 300))
            host.frame = NSRect(x: 0, y: 0, width: 300, height: 10)
            host.layoutSubtreeIfNeeded()
            return host.fittingSize.height
        }
        var short = BossOperatorQuestionCapture.confirmationExampleQuestion(after: false)
        short.explanation = "A short explanation."
        var long = short
        long.explanation = String(repeating: "Another paragraph of explanation. ", count: 80)
        XCTAssertEqual(height(short), height(long), accuracy: 0.5)
        var scope = BossOperatorQuestionCapture.scopeExampleQuestion(after: false)
        scope.choiceItems = scope.choiceItems.map {
            var item = $0
            item.detail = "Short."
            item.evidence = "Short."
            return item
        }
        var longScope = scope
        longScope.choiceItems = scope.choiceItems.map {
            var item = $0
            item.detail = String(repeating: "More detail. ", count: 200)
            item.evidence = String(repeating: "More evidence. ", count: 200)
            return item
        }
        XCTAssertEqual(height(scope), height(longScope), accuracy: 0.5)
    }

    func testCardOffersDetailsAndKeepsAnswerControls() {
        AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(
                WorkBoardCardOperatorQuestion(
                    slice: .init(presentation: BossOperatorQuestionCapture.confirmationExampleQuestion(after: true))
                ),
                size: CGSize(width: 460, height: 600)
            )
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("operator-question-details", in: host))
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("operator-question-choice-0", in: host))
        }
    }

    func testTechnicalDetailsRenderMarkdownWhenExpanded() throws {
        let markdownDetails = """
        - **Ended-request early return hiding other states:** the `retry` path skips cleanup
        - a second bullet
        """
        let explanation = try XCTUnwrap(FindingDecisionExplanation(
            BossOperatorQuestionCapture.scopeExample.replacingOccurrences(
                of: "The old prioritize_conflict_revision function persisted dependency edges and changed executions to waiting_dependency; an existing linked conflict revision returns StillLive.",
                with: markdownDetails
            ),
            choices: BossOperatorQuestionCapture.scopeChoices
        ))
        XCTAssertEqual(explanation.details, markdownDetails)
        let markdown = try render(FindingDecisionContent(explanation: explanation, detailsExpanded: true))
        let plainExplanation = try XCTUnwrap(FindingDecisionExplanation(
            BossOperatorQuestionCapture.scopeExample.replacingOccurrences(
                of: "The old prioritize_conflict_revision function persisted dependency edges and changed executions to waiting_dependency; an existing linked conflict revision returns StillLive.",
                with: "Ended-request early return hiding other states: the retry path skips cleanup\na second bullet"
            ),
            choices: BossOperatorQuestionCapture.scopeChoices
        ))
        let plain = try render(FindingDecisionContent(explanation: plainExplanation, detailsExpanded: true))
        XCTAssertNotEqual(
            markdown, plain,
            "Technical details must paint a bullet list, bold, and a code span"
        )
        XCTAssertEqual(
            try render(FindingDecisionContent(explanation: explanation)),
            try render(FindingDecisionContent(explanation: plainExplanation)),
            "Markdown in Technical details must stay collapsed until the disclosure is opened"
        )
    }

    func testFullViewShowsTheBodyAndTheSameAnswerButtons() throws {
        let presentation = BossOperatorQuestionCapture.confirmationExampleQuestion(after: true)
        AccessibilityTestHelpers.withAccessibilityTree {
            let host = hosted(
                OperatorQuestionFullView(question: presentation, onClose: {}),
                size: CGSize(width: 560, height: 1200)
            )
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("operator-question-close", in: host))
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("operator-question-choice-0", in: host),
                            "answering must be possible from the full-question window")
            XCTAssertNil(AccessibilityTestHelpers.findIdentifier("operator-question-details", in: host))
        }
        let summary = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)))
        let full = try render(OperatorQuestionFullView(question: presentation))
        XCTAssertNotEqual(summary, full)
    }

    private func render<V: View>(_ view: V) throws -> Data {
        let host = NSHostingView(rootView: view.padding(12))
        host.frame = NSRect(x: 0, y: 0, width: 460, height: 1100)
        host.layoutSubtreeIfNeeded()
        let image = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: image)
        return try XCTUnwrap(image.representation(using: .png, properties: [:]))
    }

    private func hosted<V: View>(_ view: V, size: CGSize) -> NSHostingView<some View> {
        let host = NSHostingView(rootView: view.padding(12))
        host.frame = NSRect(origin: .zero, size: size)
        host.layoutSubtreeIfNeeded()
        if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
        return host
    }
}
