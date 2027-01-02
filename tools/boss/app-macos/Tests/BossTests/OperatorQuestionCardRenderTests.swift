import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Renders the card's inline question block through a detached
/// `NSHostingView` (no `NSWindow` — that path segfaults under the bazel
/// XCTest host; see `BossCaptureTests`). Pins the two behaviours the data
/// layer cannot: the question truncates at three lines, and the Yes/No
/// buttons are visibly disabled while an answer is in flight.
@MainActor
final class OperatorQuestionCardRenderTests: XCTestCase {
    private func incomplete(reason: String?, recommendation: String = "Review the worker explanation.") -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(question: OperatorQuestion(
            id: "oq_incomplete_test", text: "The worker could not finish. What should happen next?",
            answerType: .multipleChoice,
            explanation: "Context:\nChoose how to continue.\nRecommendation:\n" + recommendation + "\nDetails:\nOriginal evidence.",
            askedAt: "123", executionID: "worker", runSummary: reason,
            choices: ["Re-run as is", "Edit brief and re-run", "Park"]),
            answerInFlight: false, errorMessage: nil)
    }

    func testIncompleteReasonUsesRecordedWordsAndExplicitMissingReason() throws {
        let reason = "The staging token expired.\n  Keep `this` wording.\n"
        XCTAssertEqual(incomplete(reason: reason).stoppedReason, reason)
        for missing in [nil, "", " \n"] as [String?] {
            XCTAssertEqual(incomplete(reason: missing).stoppedReason, "The worker gave no reason")
        }
        XCTAssertNil(presentation().stoppedReason)
        let size = CGSize(width: 560, height: 640)
        let short = try renderView(OperatorQuestionFullView(question: incomplete(reason: reason)), size: size)
        let missing = try renderView(OperatorQuestionFullView(question: incomplete(reason: nil)), size: size)
        XCTAssertFalse(isUniformlyBlank(short))
        XCTAssertNotEqual(short.representation(using: .png, properties: [:]), missing.representation(using: .png, properties: [:]))
    }

    func testIncompleteLongReasonIsClippedAndCanExpandWithoutOpeningDetails() throws {
        let reason = String(repeating: "The staging token expired; the remote service refused access.\n", count: 12)
        let question = incomplete(reason: reason)
        XCTAssertEqual(question.stoppedReason, reason)
        let size = CGSize(width: 560, height: 1000)
        let clipped = try renderView(OperatorQuestionFullView(question: question), size: size)
        let expanded = try renderView(OperatorQuestionFullView(question: question, stoppedReasonExpanded: true), size: size)
        XCTAssertFalse(isUniformlyBlank(clipped))
        XCTAssertNotEqual(clipped.representation(using: .png, properties: [:]), expanded.representation(using: .png, properties: [:]))
    }

    func testIncompleteCoordinatorAssessmentIsVisibleBeforeOpeningDetails() throws {
        let assessment = "The same brief will stop again because the staging token has expired."
        let question = incomplete(reason: "Credentials unavailable", recommendation: assessment)
        XCTAssertEqual(OperatorQuestionExplanation(question.explanation, choices: question.choices)?.recommendation, assessment)
        let size = CGSize(width: 560, height: 640)
        let reviewed = try renderView(OperatorQuestionFullView(question: question), size: size)
        let original = try renderView(OperatorQuestionFullView(question: incomplete(reason: "Credentials unavailable")), size: size)
        XCTAssertFalse(isUniformlyBlank(reviewed))
        XCTAssertNotEqual(reviewed.representation(using: .png, properties: [:]), original.representation(using: .png, properties: [:]))
    }

    private let width: CGFloat = 280

    func testQuestionTruncatesAtThreeLines() throws {
        let oneLine = fittingHeight(of: presentation(text: "Approve the bypass?"))
        let sixLines = fittingHeight(of: presentation(text: words(count: 60)))
        let fortyLines = fittingHeight(of: presentation(text: words(count: 400)))
        guard oneLine > 0 else {
            throw XCTSkip("host did not lay the view out; offscreen SwiftUI sizing unavailable")
        }

        XCTAssertGreaterThan(sixLines, oneLine, "a long question must grow past a one-line question")
        XCTAssertEqual(
            sixLines, fortyLines, accuracy: 0.5,
            "past three lines the inline text is clamped, so a 500-character question is no taller than a six-line one"
        )
    }

    func testThreeLineLimitIsTheDocumentedInlineCap() {
        XCTAssertEqual(OperatorQuestionPresentation.inlineLineLimit, 3)
    }

    func testAnswerButtonsRenderDisabledWhileAnAnswerIsInFlight() throws {
        let idle = try render(presentation(answerInFlight: false))
        let inFlight = try render(presentation(answerInFlight: true))
        guard !isUniformlyBlank(idle) else {
            throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
        }

        XCTAssertNotEqual(
            idle.representation(using: .png, properties: [:]),
            inFlight.representation(using: .png, properties: [:]),
            "disabled Yes/No buttons must draw differently from enabled ones"
        )
    }

    func testButtonsAreNamedForTheEnginesOptionLabels() throws {
        let yesNo = try render(presentation())
        let named = try render(presentation(optionLabels: AnswerOptionLabels(yes: "Split", no: "Bypass limit")))
        let renamed = try render(presentation(optionLabels: AnswerOptionLabels(yes: "Land first", no: "Keep one PR")))
        guard !isUniformlyBlank(yesNo) else {
            throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
        }
        let png = { (rep: NSBitmapImageRep) in rep.representation(using: .png, properties: [:]) }
        XCTAssertNotEqual(png(yesNo), png(named), "named options must replace the Yes / No labels")
        XCTAssertNotEqual(png(named), png(renamed), "the card shows whatever names the engine sent")
    }

    func testRefusalTextIsRenderedUnderTheButtons() throws {
        let plain = fittingHeight(of: presentation())
        let refused = fittingHeight(of: presentation(error: "This question no longer exists."))
        guard plain > 0 else {
            throw XCTSkip("host did not lay the view out; offscreen SwiftUI sizing unavailable")
        }
        XCTAssertGreaterThan(refused, plain)
    }

    func testFullQuestionViewRendersRunSummarySeparatelyFromExplanation() throws {
        var question = presentation()
        question.runSummary = "Prepared migration changes and stopped for authorization."
        let first = try renderView(OperatorQuestionFullView(question: question, detailsExpanded: true), size: CGSize(width: 560, height: 640))
        question.runSummary = "Validated the migration; all checks passed before asking."
        let second = try renderView(OperatorQuestionFullView(question: question, detailsExpanded: true), size: CGSize(width: 560, height: 640))
        XCTAssertFalse(isUniformlyBlank(first), "The full-question view must render visible content")
        XCTAssertNotEqual(
            first.representation(using: .png, properties: [:]),
            second.representation(using: .png, properties: [:]),
            "Changing only the run summary must change the full-question view"
        )
    }

    func testFullQuestionViewShowsTheProposedPrerequisiteTask() throws {
        var question = presentation()
        let plain = try renderView(OperatorQuestionFullView(question: question, detailsExpanded: true), size: CGSize(width: 560, height: 640))
        question.prerequisiteTask = PrerequisiteTaskProposal(
            name: "Fix the retention-cleanup fixture race",
            brief: "The shared fixture races retention cleanup. Fix it on main."
        )
        let proposed = try renderView(OperatorQuestionFullView(question: question, detailsExpanded: true), size: CGSize(width: 560, height: 640))
        XCTAssertFalse(isUniformlyBlank(proposed), "The full-question view must render visible content")
        XCTAssertNotEqual(
            plain.representation(using: .png, properties: [:]),
            proposed.representation(using: .png, properties: [:]),
            "A prerequisite proposal must add the task's name and brief to the full-question view"
        )
    }

    func testFullQuestionViewCollapsesTechnicalContentByDefault() throws {
        var question = presentation()
        let plain = try renderView(OperatorQuestionFullView(question: question), size: CGSize(width: 560, height: 640))
        question.runSummary = "Technical run summary that must remain reachable."
        question.prerequisiteTask = PrerequisiteTaskProposal(name: "Prerequisite", brief: "Technical task brief.")
        let collapsed = try renderView(OperatorQuestionFullView(question: question), size: CGSize(width: 560, height: 640))
        let expanded = try renderView(
            OperatorQuestionFullView(question: question, detailsExpanded: true),
            size: CGSize(width: 560, height: 640)
        )
        XCTAssertFalse(isUniformlyBlank(collapsed))
        XCTAssertEqual(plain.representation(using: .png, properties: [:]), collapsed.representation(using: .png, properties: [:]))
        XCTAssertNotEqual(collapsed.representation(using: .png, properties: [:]), expanded.representation(using: .png, properties: [:]))
    }

    func testLabeledExplanationShowsDecisionAndKeepsEvidenceExpandable() throws {
        let explanation = "Context:\nEdits can be lost.\nYes:\nResend unsent edits. Small change.\nNo:\nWork stays blocked. Bigger change.\nRecommendation:\nYes, to avoid duplicates.\nDetails:\n"
        let first = presentation(explanation: explanation + "First technical evidence.")
        let second = presentation(explanation: explanation + "Different technical evidence.")
        let size = CGSize(width: 560, height: 640)
        let collapsed = try renderView(OperatorQuestionFullView(question: first), size: size)
        let otherCollapsed = try renderView(OperatorQuestionFullView(question: second), size: size)
        let expanded = try renderView(OperatorQuestionFullView(question: first, detailsExpanded: true), size: size)
        let otherExpanded = try renderView(OperatorQuestionFullView(question: second, detailsExpanded: true), size: size)
        XCTAssertFalse(isUniformlyBlank(collapsed))
        XCTAssertEqual(collapsed.representation(using: .png, properties: [:]), otherCollapsed.representation(using: .png, properties: [:]))
        XCTAssertNotEqual(expanded.representation(using: .png, properties: [:]), otherExpanded.representation(using: .png, properties: [:]))

        let changedAnswer = presentation(explanation: explanation.replacingOccurrences(of: "Resend unsent edits.", with: "Ask you to check each edit."))
        XCTAssertNotEqual(
            try renderView(OperatorQuestionFullView(question: first), size: size).representation(using: .png, properties: [:]),
            try renderView(OperatorQuestionFullView(question: changedAnswer), size: size).representation(using: .png, properties: [:]),
            "The full question must display what each answer does before Details is opened"
        )
        XCTAssertEqual(
            try render(first).representation(using: .png, properties: [:]),
            try render(changedAnswer).representation(using: .png, properties: [:]),
            "The card shows only the summary, so the answer meanings must not change it"
        )
    }

    func testCoordinatorWireProjectionSupportsUnrunChoresAndEveryOrigin() throws {
        let origins: [String] = ["rewritten", "raised_by_coordinator", "passthrough_unavailable",
                                 "passthrough_timeout", "passthrough_loop_cap", "passthrough_rate_limit"]
        for origin in origins {
            let wire: [String: Any] = [
                "id": "question", "text": "Has the host token been renewed?", "asked_at": "123",
                "answer_type": ["kind": "yes_no"],
                "provenance": ["gatekeeper_event_id": "event", "origin": origin,
                               "decision_summary": "Builds need a new token.",
                               "original_question": ["text": "Original?", "explanation": "Original evidence.",
                                                     "run_summary": "Original run."]],
            ]
            let question = try XCTUnwrap(OperatorQuestion.parse(wire))
            XCTAssertEqual(question.executionID, "")
            let projected = OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil)
            XCTAssertEqual(projected.provenance?.origin.rawValue, origin)
            XCTAssertEqual(projected.provenance?.originalQuestion?.runSummary, "Original run.")
            XCTAssertEqual(projected.provenance?.decisionSummary, "Builds need a new token.")
            XCTAssertGreaterThan(fittingHeight(of: projected), 0)
        }
        XCTAssertNil(OperatorQuestionProvenance.parse(["origin": "future_origin", "gatekeeper_event_id": "event"]))
    }

    func testChoiceConsequencesParseInButtonOrderAndRenderInFullQuestion() throws {
        let choices = ["Renew token", "Use another host"]
        let text = "Context:\nBuilds are blocked.\nRenew token:\nResume builds on this host.\nUse another host:\nMove waiting builds to the spare.\nRecommendation:\nRenew the token.\nDetails:\nRenew token:\nVerbatim evidence."
        let explanation = try XCTUnwrap(OperatorQuestionExplanation(text, choices: choices))
        XCTAssertEqual(explanation.consequences.map(\.label), choices)
        XCTAssertEqual(explanation.consequences.map(\.text), ["Resume builds on this host.", "Move waiting builds to the spare."])
        XCTAssertEqual(explanation.details, "Renew token:\nVerbatim evidence.")
        XCTAssertNil(OperatorQuestionExplanation(text, choices: choices.reversed()))
        XCTAssertNil(OperatorQuestionExplanation(text.replacingOccurrences(of: "Move waiting builds to the spare.", with: ""), choices: choices))
        XCTAssertNotNil(OperatorQuestionExplanation("Context:\nOld card.\nRecommendation:\nChoose a host.", choices: choices))
        var first = presentation(explanation: text)
        first.choices = choices
        var second = presentation(explanation: text.replacingOccurrences(of: "Resume builds on this host.", with: "Resume all waiting builds after renewing credentials."))
        second.choices = choices
        let size = CGSize(width: 560, height: 640)
        XCTAssertNotEqual(try renderView(OperatorQuestionFullView(question: first), size: size).representation(using: .png, properties: [:]),
                          try renderView(OperatorQuestionFullView(question: second), size: size).representation(using: .png, properties: [:]),
                          "The full question must show each answer's consequence")
        XCTAssertEqual(try render(first).representation(using: .png, properties: [:]),
                       try render(second).representation(using: .png, properties: [:]),
                       "The card shows only the summary")
    }

    func testFullQuestionViewRendersMarkdownInParsedDetails() throws {
        let markdownDetails = """
        - **Ended-request early return hiding other states:** the `retry` path skips cleanup
        - a second bullet
        """
        func labeled(_ details: String) -> String {
            """
            Context:
            Builds are blocked.
            Yes:
            Resume builds.
            No:
            Keep waiting.
            Recommendation:
            Yes, to unblock.
            Details:
            \(details)
            """
        }
        XCTAssertEqual(try XCTUnwrap(OperatorQuestionExplanation(labeled(markdownDetails))).details, markdownDetails)

        let withMarkdown = presentation(explanation: labeled(markdownDetails))
        let withPlain = presentation(explanation: labeled(
            "Ended-request early return hiding other states: the retry path skips cleanup\na second bullet"
        ))
        let size = CGSize(width: 560, height: 640)
        let expandedMarkdown = try renderView(
            OperatorQuestionFullView(question: withMarkdown, detailsExpanded: true), size: size
        )
        let expandedPlain = try renderView(
            OperatorQuestionFullView(question: withPlain, detailsExpanded: true), size: size
        )
        XCTAssertFalse(isUniformlyBlank(expandedMarkdown), "The full-question view must render visible content")
        XCTAssertNotEqual(
            expandedMarkdown.representation(using: .png, properties: [:]),
            expandedPlain.representation(using: .png, properties: [:]),
            "Parsed Details must paint a bullet list, bold, and a code span, not the same text without those markers"
        )
        XCTAssertEqual(
            try renderView(OperatorQuestionFullView(question: withMarkdown), size: size)
                .representation(using: .png, properties: [:]),
            try renderView(OperatorQuestionFullView(question: withPlain), size: size)
                .representation(using: .png, properties: [:]),
            "Markdown in Details must stay collapsed until the disclosure is opened"
        )
    }

    func testProvenanceNarrativeIsHiddenAndOriginalDisclosureRendersIndependently() throws {
        var first = presentation(text: "Renew the token?")
        first.provenance = OperatorQuestionProvenance(
            gatekeeperEventID: "event", origin: .rewritten, decisionSummary: "Builds need credentials.",
            originalQuestion: .init(text: "Original worker question", explanation: "Original evidence", runSummary: "Original run")
        )
        var second = first
        second.provenance?.originalQuestion = .init(text: "Different original question", explanation: "Different evidence", runSummary: "Different run")
        func fullQuestion(_ question: OperatorQuestionPresentation, expanded: Bool) throws -> Data? {
            try renderView(OperatorQuestionFullView(question: question, originalExpanded: expanded),
                           size: CGSize(width: 560, height: 640)).representation(using: .png, properties: [:])
        }
        XCTAssertEqual(try fullQuestion(first, expanded: false), try fullQuestion(second, expanded: false))
        XCTAssertNotEqual(try fullQuestion(first, expanded: true), try fullQuestion(second, expanded: true))
        // The coordinator's process narrative never paints on the card, in either card style.
        second = first
        second.provenance?.decisionSummary = "Several builds are waiting for a renewed host token."
        XCTAssertEqual(try fullQuestion(first, expanded: false), try fullQuestion(second, expanded: false))
        second.provenance = .init(gatekeeperEventID: "raised", origin: .raisedByCoordinator)
        XCTAssertEqual(try render(first).representation(using: .png, properties: [:]),
                       try render(second).representation(using: .png, properties: [:]))
    }

    // MARK: - Helpers

    func testInReviewAttentionRendersEngineLabelsAndLegacyFallback() throws {
        let group = try JSONDecoder().decode(AttentionGroup.self, from: Data("""
        {"id":"review_question","product_id":"product","kind":"question",
         "source_kind":"task_transcript","grouping_key":"worker_question|execution",
         "generation":0,"state":"open","created_at":"123"}
        """.utf8))
        var member = try JSONDecoder().decode(Attention.self, from: Data("""
        {"id":"split_question","group_id":"review_question","ordinal":1,
         "answer_state":"open","created_at":"123","question_type":"yes_no",
         "prompt_text":"How should the change be delivered?","confidence_source":"structured","score":1}
        """.utf8))
        let model = ChatViewModel(socketPath: "/tmp/boss-attention-render-\(UUID().uuidString).sock")
        func renderRow() throws -> Data? {
            let row = AttentionMemberRow(model: model, group: group, member: member, promptDraft: .constant(""))
                .environmentObject(model)
            return try renderView(row, size: CGSize(width: 440, height: 140))
                .representation(using: .png, properties: [:])
        }
        let legacy = try renderRow()
        member.choiceOptions = "{\"yes\":\"Split\",\"no\":\"Bypass limit\"}"
        let split = try renderRow()
        member.choiceOptions = "{\"yes\":\"Land first\",\"no\":\"Keep one PR\"}"
        let renamed = try renderRow()
        XCTAssertNotNil(legacy)
        XCTAssertNotEqual(legacy, split, "The attention picker must replace Yes/No with the engine's labels")
        XCTAssertNotEqual(split, renamed, "The attention picker must render the supplied names")
        member.choiceOptions = "not-json"
        XCTAssertEqual(legacy, try renderRow(), "Invalid legacy labels fall back to Yes/No")
    }

    // MARK: Per-item (review-scope) decisions

    private static let scopeChoices = [
        "In scope: add to a revision",
        "Out of scope: drop",
        "Separate work: propose a follow-up",
    ]

    private func scopeItems(_ count: Int) -> [OperatorChoiceItem] {
        (1...count).map { index in
            OperatorChoiceItem(
                id: "f\(index)",
                label: "Finding \(index) summary",
                file: "src/file\(index).rs",
                detail: "The reviewer's detail for finding \(index)."
            )
        }
    }

    private func scopePresentation(items: Int, choices: [String]? = nil, answerInFlight: Bool = false) -> OperatorQuestionPresentation {
        var question = presentation(
            text: "A review finding goes beyond what PR #42 set out to do. What should happen to it?",
            explanation: "Each finding is held until you decide.",
            answerInFlight: answerInFlight
        )
        question.choices = choices ?? Self.scopeChoices
        question.choiceItems = scopeItems(items)
        question.subject = OperatorQuestionSubject(
            prNumber: 42,
            prURL: "https://github.com/o/r/pull/42",
            workItemID: "task_1",
            workItemName: "Rework the importer"
        )
        return question
    }

    func testOneItemDecisionLaysOutEveryChoiceInlineRatherThanBehindAMenu() throws {
        let three = fittingHeight(of: scopePresentation(items: 1))
        let one = fittingHeight(of: scopePresentation(items: 1, choices: [Self.scopeChoices[0]]))
        guard one > 0 else {
            throw XCTSkip("host did not lay the view out; offscreen SwiftUI sizing unavailable")
        }
        XCTAssertGreaterThan(
            three, one + 30,
            "all three choices must occupy their own rows on the card, not collapse into a one-row menu"
        )
        let rep = try render(scopePresentation(items: 1))
        XCTAssertFalse(isUniformlyBlank(rep))
    }

    func testThreeItemDecisionShowsEveryItemsChoicesInline() throws {
        let one = fittingHeight(of: scopePresentation(items: 1))
        let three = fittingHeight(of: scopePresentation(items: 3))
        guard one > 0 else {
            throw XCTSkip("host did not lay the view out; offscreen SwiftUI sizing unavailable")
        }
        // Compact extra item: headline (~17pt) + three small choice rows. Each
        // row is `.controlSize(.small)` with 4pt vertical padding (~19pt) and
        // 4pt of VStack spacing between rows, plus 5pt between the headline
        // and the buttons — about 87pt. 60pt is a conservative floor for two
        // extra items (120pt); a missing item still fails it. A missing single
        // choice-button row (~19pt) would not, so the identifiers below pin
        // every button.
        XCTAssertGreaterThan(three, one + 2 * 60, "every item must show its own set of choice buttons")
        withAccessibilityTree {
            let host = NSHostingView(rootView: block(scopePresentation(items: 3)))
            host.frame = NSRect(x: 0, y: 0, width: width, height: 900)
            host.layoutSubtreeIfNeeded()
            for item in 1...3 {
                for choice in 0...2 {
                    XCTAssertNotNil(
                        findIdentifier("operator-question-item-f\(item)-choice-\(choice)", in: host),
                        "item f\(item) must show choice button \(choice)"
                    )
                }
            }
        }
    }

    func testSelectedChoiceIsDrawnDifferentlyFromUnselected() throws {
        func rep(_ selection: String?) throws -> Data? {
            try renderView(
                OperatorQuestionItemChoiceButtons(
                    itemID: "f1", choices: Self.scopeChoices, selection: selection, onSelect: { _ in }
                )
                .padding(12)
                .frame(width: width)
            ).representation(using: .png, properties: [:])
        }
        let none = try rep(nil)
        let first = try rep(Self.scopeChoices[0])
        let second = try rep(Self.scopeChoices[1])
        guard let none else { throw XCTSkip("render produced no PNG") }
        XCTAssertNotEqual(none, first, "choosing an option must mark it")
        XCTAssertNotEqual(first, second, "the mark must follow the chosen option")
    }

    func testSubmitNeedsAnOfferedChoiceForEveryItem() {
        let items = scopeItems(3)
        let choices = Self.scopeChoices
        XCTAssertFalse(OperatorQuestionItemChoiceButtons.isComplete(items: items, choices: choices, selections: [:]))
        XCTAssertFalse(
            OperatorQuestionItemChoiceButtons.isComplete(
                items: items, choices: choices, selections: ["f1": choices[0], "f2": choices[1]]
            )
        )
        XCTAssertFalse(
            OperatorQuestionItemChoiceButtons.isComplete(
                items: items, choices: choices, selections: ["f1": choices[0], "f2": choices[1], "f3": "not offered"]
            )
        )
        XCTAssertTrue(
            OperatorQuestionItemChoiceButtons.isComplete(
                items: items, choices: choices,
                selections: ["f1": choices[0], "f2": choices[1], "f3": choices[2]]
            )
        )
    }

    func testSingleItemAnswersOnClickWithoutSubmit() {
        let question = scopePresentation(items: 1)
        var state = OperatorItemAnswerState()
        var answers: [OperatorAnswer] = []
        XCTAssertFalse(state.showsSubmit(question))
        state.select("f1", choice: Self.scopeChoices[0], question: question) { answers.append($0) }
        XCTAssertEqual(answers, [.perItemChoice(["f1": Self.scopeChoices[0]])])
        state.submit(question) { answers.append($0) }
        XCTAssertEqual(answers.count, 1)
    }

    func testMultipleItemsWaitForCompleteSelectionAndSubmit() {
        var question = scopePresentation(items: 3)
        var state = OperatorItemAnswerState()
        var answers: [OperatorAnswer] = []
        XCTAssertTrue(state.showsSubmit(question))
        state.select("f1", choice: Self.scopeChoices[0], question: question) { answers.append($0) }
        XCTAssertFalse(state.canSubmit(question))
        state.submit(question) { answers.append($0) }
        XCTAssertTrue(answers.isEmpty)
        state.select("f2", choice: Self.scopeChoices[1], question: question) { answers.append($0) }
        state.select("f3", choice: Self.scopeChoices[2], question: question) { answers.append($0) }
        XCTAssertTrue(answers.isEmpty)
        XCTAssertTrue(state.canSubmit(question))
        question = scopePresentation(items: 3, answerInFlight: true)
        state.submit(question) { answers.append($0) }
        XCTAssertTrue(answers.isEmpty)
        question = scopePresentation(items: 3)
        state.submit(question) { answers.append($0) }
        XCTAssertEqual(answers, [.perItemChoice([
            "f1": Self.scopeChoices[0], "f2": Self.scopeChoices[1], "f3": Self.scopeChoices[2],
        ])])
    }

    func testBulkSelectAllAnswersEveryFindingImmediately() {
        let choices = ["Accept: leave out of this PR", "Fix in this PR"]
        let question = OperatorQuestionPresentation(
            questionID: "oq_scope_disp",
            text: "Decide whether to leave 2 review findings out of this PR?",
            explanation: "Review each finding before deciding.",
            askedAt: "1790000000",
            answerInFlight: false,
            errorMessage: nil,
            choices: choices,
            choiceItems: [
                OperatorChoiceItem(
                    id: "C2",
                    label: "Full-stack gaps described only in prose",
                    severity: "high",
                    summary: "Integration tests skip coordinator RPC routing.",
                    file: "tools/boss/engine/core/src/coordinator.rs",
                    evidence: "Partial harness at src/coordinator.rs:42.",
                    recommendation: "Automatable in this PR.",
                    recommendedChoice: choices[1],
                    sourceURL: "https://github.com/spinyfin/mono/pull/4315",
                    sourceLabel: "PR #4315 review"
                ),
                OperatorChoiceItem(
                    id: "C3",
                    label: "Production calibration snapshot not performed",
                    severity: "high",
                    summary: "Requires live production database metrics.",
                    evidence: "Sandbox has no production DB access.",
                    recommendation: "Worker cannot do this: requires production data.",
                    recommendedChoice: choices[0],
                    sourceURL: "https://github.com/spinyfin/mono/pull/4315#discussion_r987654",
                    sourceLabel: "Review comment"
                ),
            ],
            bulkLabels: ["Accept all", "Fix all"]
        )
        var state = OperatorItemAnswerState()
        var answers: [OperatorAnswer] = []
        state.selectAll(choices[0], question: question) { answers.append($0) }
        XCTAssertEqual(answers, [.perItemChoice(["C2": choices[0], "C3": choices[0]])])
        state.selectAll(choices[1], question: question) { answers.append($0) }
        XCTAssertEqual(answers.last, .perItemChoice(["C2": choices[1], "C3": choices[1]]))
    }

    func testTwoFindingScopeDispositionCardRendersNonBlank() throws {
        let choices = ["Accept: leave out of this PR", "Fix in this PR"]
        let question = OperatorQuestionPresentation(
            questionID: "oq_scope_disp_render",
            text: "Decide whether to leave 2 review findings out of this PR?",
            explanation: "Review each finding before deciding.",
            askedAt: "1790000000",
            answerInFlight: false,
            errorMessage: nil,
            choices: choices,
            choiceItems: [
                OperatorChoiceItem(
                    id: "C2",
                    label: "Full-stack gaps described only in prose",
                    severity: "high",
                    summary: "Integration tests skip coordinator RPC routing.",
                    file: "tools/boss/engine/core/src/coordinator.rs",
                    evidence: "Partial harness at src/coordinator.rs:42.",
                    recommendation: "Automatable in this PR.",
                    recommendedChoice: choices[1],
                    sourceURL: "https://github.com/spinyfin/mono/pull/4315",
                    sourceLabel: "PR #4315 review"
                ),
                OperatorChoiceItem(
                    id: "C3",
                    label: "Production calibration snapshot not performed",
                    severity: "high",
                    summary: "Requires live production database metrics.",
                    evidence: "Sandbox has no production DB access.",
                    recommendation: "Worker cannot do this: requires production data.",
                    recommendedChoice: choices[0],
                    sourceURL: "https://github.com/spinyfin/mono/pull/4315#discussion_r987654",
                    sourceLabel: "Review comment"
                ),
            ],
            bulkLabels: ["Accept all", "Fix all"],
            subject: OperatorQuestionSubject(
                prNumber: 4315,
                prURL: "https://github.com/spinyfin/mono/pull/4315",
                workItemID: "rev_1",
                workItemName: "PR #4315 review findings"
            )
        )
        let rep = try render(question)
        XCTAssertFalse(isUniformlyBlank(rep), "two-finding scope-disposition card must paint content")
    }

    func testSingleFindingHasOneTitleAndInlineEffects() throws {
        try assertFindingCard(items: 1)
    }

    func testMultipleFindingsHaveOneTitleEachAndInlineEffects() throws {
        try assertFindingCard(items: 3)
    }

    private func assertFindingCard(items count: Int) throws {
        var question = scopePresentation(items: count, choices: ["Accept: leave out of this PR", "Fix in this PR"])
        for index in question.choiceItems.indices {
            question.choiceItems[index].scopeDeferral = ScopeDeferralStatus(
                claimedTracking: true,
                confirmEffect: "Accept files a follow-up after this PR merges.",
                rejectEffect: "Fix resumes this revision."
            )
        }
        XCTAssertFalse(isUniformlyBlank(try render(question)))
        withAccessibilityTree {
            let host = NSHostingView(rootView: block(question))
            host.frame = NSRect(x: 0, y: 0, width: width, height: 1600)
            host.layoutSubtreeIfNeeded()
            for item in question.choiceItems {
                XCTAssertEqual(countText(item.label, in: host), 1, "Each finding title appears once")
                XCTAssertNotNil(findIdentifier("operator-question-item-\(item.id)-effect-0", in: host))
                XCTAssertNotNil(findIdentifier("operator-question-item-\(item.id)-effect-1", in: host))
            }
            XCTAssertNotNil(findIdentifier("operator-question-no-followup-filed", in: host))
            XCTAssertNil(findIdentifier("operator-question-confirm-effect", in: host))
            XCTAssertNil(findIdentifier("operator-question-reject-effect", in: host))
        }
    }

    // MARK: - Every engine question kind has a renderer

    /// Reads the engine's `OperatorAnswerType` enum from its Rust source, so a
    /// kind added there fails here until the app can show and answer it.
    func testEveryEngineQuestionKindShowsItsQuestionAndAnswerControls() throws {
        let kinds = try engineQuestionKinds()
        XCTAssertTrue(kinds.contains("yes_no"), "the enum scan found no `YesNo` variant; has the engine enum moved? Found: \(kinds)")
        for kind in kinds {
            let answerType = try XCTUnwrap(
                OperatorQuestion.AnswerType(rawValue: kind),
                "The engine can raise `\(kind)` questions but the app has no OperatorQuestion.AnswerType for them, so the board would show Needs Answer with no question"
            )
            let question = try XCTUnwrap(
                OperatorQuestion.parse(Self.wirePayload(answerType)),
                "A well-formed `\(kind)` question did not decode, so the board would show Needs Answer with no question"
            )
            XCTAssertEqual(question.answerType, answerType)
            let presentation = OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil)
            let expected: [String]
            switch answerType.controls {
            case .twoAnswers:
                expected = ["operator-question-yes", "operator-question-no"]
            case .oneButtonPerChoice:
                expected = question.choices.indices.map { "operator-question-choice-\($0)" }
            case .choicePerItem:
                expected = question.choiceItems.flatMap { item in
                    question.choices.indices.map { "operator-question-item-\(item.id)-choice-\($0)" }
                }
            case .textField:
                expected = ["operator-question-prompt", "operator-question-submit"]
            }
            XCTAssertFalse(expected.isEmpty, "`\(kind)` renders no answer controls")
            withAccessibilityTree {
                for view in [AnyView(block(presentation)), AnyView(OperatorQuestionFullView(question: presentation))] {
                    let host = NSHostingView(rootView: view)
                    host.frame = NSRect(x: 0, y: 0, width: 560, height: 1200)
                    host.layoutSubtreeIfNeeded()
                    XCTAssertNotNil(findIdentifier("operator-question-text", in: host), "`\(kind)` question text is not shown")
                    for identifier in expected {
                        XCTAssertNotNil(findIdentifier(identifier, in: host), "`\(kind)` is missing answer control \(identifier)")
                    }
                }
            }
        }
    }

    func testYesNoWaitCardSaysWhatNoWaitsFor() throws {
        let question = try XCTUnwrap(OperatorQuestion.parse(Self.wirePayload(.yesNoWait)))
        XCTAssertEqual(question.prerequisiteTask?.name, "Push our changes to the fork")
        XCTAssertEqual(question.prerequisiteTask?.confirmedByPerson, true)
        let presentation = OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil)
        withAccessibilityTree {
            let card = NSHostingView(rootView: block(presentation))
            card.frame = NSRect(x: 0, y: 0, width: width, height: 600)
            card.layoutSubtreeIfNeeded()
            XCTAssertNotNil(findIdentifier("operator-question-person-confirmation", in: card))
            XCTAssertNil(findIdentifier("operator-question-person-confirmation-brief", in: card), "the card keeps the how-to in the full question")
            let full = NSHostingView(rootView: OperatorQuestionFullView(question: presentation))
            full.frame = NSRect(x: 0, y: 0, width: 560, height: 1200)
            full.layoutSubtreeIfNeeded()
            XCTAssertNotNil(findIdentifier("operator-question-person-confirmation-brief", in: full))
        }
    }

    /// Variant names of `pub enum OperatorAnswerType`, as their wire `kind`.
    private func engineQuestionKinds() throws -> [String] {
        let env = ProcessInfo.processInfo.environment
        let root = try XCTUnwrap(env["TEST_SRCDIR"])
        let workspace = try XCTUnwrap(env["TEST_WORKSPACE"])
        let source = try String(
            contentsOf: URL(fileURLWithPath: root).appendingPathComponent(workspace)
                .appendingPathComponent("tools/boss/protocol/src/types/proposal.rs"),
            encoding: .utf8
        )
        let lines = source.components(separatedBy: "\n")
        let start = try XCTUnwrap(lines.firstIndex(of: "pub enum OperatorAnswerType {"))
        var kinds: [String] = []
        for line in lines[(start + 1)...] {
            if line.hasPrefix("}") { break }
            // Variants sit at one indent level; fields, docs and attributes do not start with a capital there.
            guard line.hasPrefix("    "), let first = line.dropFirst(4).first, first.isUppercase else { continue }
            let name = line.dropFirst(4).prefix { $0.isLetter || $0.isNumber }
            var kind = ""
            for (index, character) in name.enumerated() {
                if character.isUppercase, index > 0 { kind.append("_") }
                kind.append(character.lowercased())
            }
            kinds.append(kind)
        }
        return kinds
    }

    /// A well-formed wire question of each kind, as the engine stores it.
    private static func wirePayload(_ answerType: OperatorQuestion.AnswerType) -> [String: Any] {
        let answer: [String: Any]
        switch answerType {
        case .yesNo:
            answer = ["kind": "yes_no"]
        case .yesNoWait:
            answer = ["kind": "yes_no_wait", "name": "Push our changes to the fork", "brief": "Push the branch and confirm CI saw the tag."]
        case .createPrerequisiteTask:
            answer = ["kind": "create_prerequisite_task", "name": "Fix the fixture race", "brief": "Fix it on main."]
        case .linkPrerequisiteTask:
            answer = ["kind": "link_prerequisite_task", "work_item_id": "task_1", "name": "Fix the fixture race"]
        case .multipleChoice:
            answer = ["kind": "multiple_choice", "choices": ["Gradual", "All at once"]]
        case .perItemChoice:
            answer = [
                "kind": "per_item_choice",
                "items": [["id": "F1", "label": "Retry loop never backs off"]],
                "choices": ["Fix in this PR", "Leave out"],
            ] as [String: Any]
        case .prompt:
            answer = ["kind": "prompt"]
        }
        return [
            "id": "oq_kind_\(answerType.rawValue)",
            "text": "Question for \(answerType.rawValue)?",
            "answer_type": answer,
            "explanation": "Context:\nWhy this is asked.\nRecommendation:\nThe first option.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ]
    }

    private func countText(_ text: String, in element: Any) -> Int {
        guard let node = element as? NSObject else { return 0 }
        let label = axProperty("accessibilityLabel", of: node) as? String
        let value = axProperty("accessibilityValue", of: node) as? String
        let matches = label == text || value == text
        return (matches ? 1 : 0) + accessibilityChildren(of: node).reduce(0) { $0 + countText(text, in: $1) }
    }

    private func presentation(
        text: String = "Approve bypass of the 30 max file limit (48 needed)?",
        explanation: String = "Sweeps 48 files.",
        answerInFlight: Bool = false,
        error: String? = nil,
        optionLabels: AnswerOptionLabels? = nil
    ) -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(
            questionID: "oq_1",
            text: text,
            explanation: explanation,
            askedAt: "1790000000",
            answerInFlight: answerInFlight,
            errorMessage: error,
            optionLabels: optionLabels
        )
    }

    private func words(count: Int) -> String {
        (0..<count).map { "word\($0)" }.joined(separator: " ")
    }

    private func block(_ presentation: OperatorQuestionPresentation) -> some View {
        WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation))
            .padding(12)
            .frame(width: width)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    private func fittingHeight(of presentation: OperatorQuestionPresentation) -> CGFloat {
        let host = NSHostingView(rootView: block(presentation))
        host.frame = NSRect(x: 0, y: 0, width: width, height: 10)
        host.layoutSubtreeIfNeeded()
        return host.fittingSize.height
    }

    private func render(_ presentation: OperatorQuestionPresentation) throws -> NSBitmapImageRep {
        try renderView(block(presentation))
    }

    private func renderView<Content: View>(_ view: Content, size: CGSize? = nil) throws -> NSBitmapImageRep {
        let host = NSHostingView(rootView: view.background(Color(nsColor: .windowBackgroundColor)))
        let height = size?.height ?? max(host.fittingSize.height, 60)
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(x: 0, y: 0, width: size?.width ?? width, height: height)
        host.layoutSubtreeIfNeeded()
        guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
            throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
        }
        host.cacheDisplay(in: host.bounds, to: rep)
        return rep
    }

    /// SwiftUI builds its virtual accessibility tree only while an AX client is active
    /// (same pattern as `FindingDecisionRenderTests`).
    private func withAccessibilityTree(_ body: () throws -> Void) rethrows {
        _ = NSApplication.shared.perform(
            NSSelectorFromString("accessibilitySetValue:forAttribute:"),
            with: NSNumber(value: true),
            with: "AXEnhancedUserInterface"
        )
        defer {
            _ = NSApplication.shared.perform(
                NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                with: NSNumber(value: false),
                with: "AXEnhancedUserInterface"
            )
        }
        try body()
    }

    private func findIdentifier(_ identifier: String, in element: Any) -> NSObject? {
        guard let node = element as? NSObject else { return nil }
        if axIdentifier(of: node) == identifier { return node }
        for child in accessibilityChildren(of: node) {
            if let match = findIdentifier(identifier, in: child) { return match }
        }
        return nil
    }

    private func axIdentifier(of node: NSObject) -> String? {
        if let accessible = node as? any NSAccessibilityProtocol {
            if let value = accessible.accessibilityIdentifier(), !value.isEmpty { return value }
        }
        if let value = axProperty("accessibilityIdentifier", of: node) as? String, !value.isEmpty {
            return value
        }
        return nil
    }

    private func accessibilityChildren(of node: NSObject) -> [Any] {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityChildren() ?? []
        }
        return axProperty("accessibilityChildren", of: node) as? [Any] ?? []
    }

    private func axProperty(_ name: String, of node: NSObject) -> Any? {
        let selector = NSSelectorFromString(name)
        guard node.responds(to: selector) else { return nil }
        return node.perform(selector)?.takeUnretainedValue()
    }

    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 4) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 4) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let pixel = [bytes[offset], bytes[offset + 1], bytes[offset + 2]]
                if let seen = first {
                    if pixel != seen { return false }
                } else {
                    first = pixel
                }
            }
        }
        return true
    }
}
