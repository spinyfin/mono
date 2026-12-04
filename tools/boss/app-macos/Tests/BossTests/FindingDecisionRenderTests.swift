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
        let plain = try render(OperatorQuestionItemChoiceButtons(
            itemID: "old-links", choices: BossOperatorQuestionCapture.scopeChoices, selection: nil, onSelect: { _ in }
        ))
        let highlighted = try render(OperatorQuestionItemChoiceButtons(
            itemID: "old-links", choices: BossOperatorQuestionCapture.scopeChoices, selection: nil,
            recommendation: recommendation, onSelect: { _ in }
        ))
        XCTAssertNotEqual(plain, highlighted, "The recommended button must have a visible highlight and reason")
        XCTAssertTrue(OperatorItemAnswerState().selections.isEmpty)
        XCTAssertFalse(OperatorItemAnswerState().canSubmit(BossOperatorQuestionCapture.scopeExampleQuestion(after: true)))
        let before = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: false))))
        let after = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: true))))
        XCTAssertNotEqual(before, after, "The full five-part explanation must render inline")
    }

    private func render<V: View>(_ view: V) throws -> Data {
        let host = NSHostingView(rootView: view.padding(12))
        host.frame = NSRect(x: 0, y: 0, width: 460, height: 1100)
        host.layoutSubtreeIfNeeded()
        let image = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: image)
        return try XCTUnwrap(image.representation(using: .png, properties: [:]))
    }
}
