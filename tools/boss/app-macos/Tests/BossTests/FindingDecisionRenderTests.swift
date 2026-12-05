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
        try withAccessibilityTree {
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
            let recommended = try XCTUnwrap(findIdentifier("operator-question-item-old-links-choice-1", in: host))
            XCTAssertFalse(
                isSelected(recommended),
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
        XCTAssertNotEqual(plain, highlighted, "The recommended button must have a visible highlight and reason")
        let before = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: false))))
        let after = try render(WorkBoardCardOperatorQuestion(slice: .init(presentation: BossOperatorQuestionCapture.scopeExampleQuestion(after: true))))
        XCTAssertNotEqual(before, after, "The full five-part explanation must render inline")
    }

    func testPreparingNoteKeepsAnswerControls() throws {
        withAccessibilityTree {
            var presentation = BossOperatorQuestionCapture.confirmationExampleQuestion(after: false)
            presentation.preparing = true
            let host = hosted(
                WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)),
                size: CGSize(width: 460, height: 900)
            )
            XCTAssertNotNil(findIdentifier("operator-question-preparing", in: host))
            XCTAssertNotNil(
                findIdentifier("operator-question-choice-0", in: host),
                "Answer controls must stay visible while the explanation is preparing"
            )
        }
    }

    func testConfirmationCardShowsTheQuestionHeadline() throws {
        withAccessibilityTree {
            let presentation = BossOperatorQuestionCapture.confirmationExampleQuestion(after: true)
            XCTAssertNotNil(FindingDecisionExplanation(presentation.explanation, choices: presentation.choices))
            let host = hosted(
                WorkBoardCardOperatorQuestion(slice: .init(presentation: presentation)),
                size: CGSize(width: 460, height: 1100)
            )
            XCTAssertNotNil(
                findIdentifier("operator-question-text", in: host),
                "The confirmation headline must stay visible above the five-part explanation"
            )
        }
    }

    private func render<V: View>(_ view: V) throws -> Data {
        let host = NSHostingView(rootView: view.padding(12))
        host.frame = NSRect(x: 0, y: 0, width: 460, height: 1100)
        host.layoutSubtreeIfNeeded()
        let image = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: image)
        return try XCTUnwrap(image.representation(using: .png, properties: [:]))
    }

    /// SwiftUI builds its virtual accessibility tree only while an AX client is active
    /// (same pattern as `MergeCardInteractionTests`).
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

    private func hosted<V: View>(_ view: V, size: CGSize) -> NSHostingView<some View> {
        let host = NSHostingView(rootView: view.padding(12))
        host.frame = NSRect(origin: .zero, size: size)
        host.layoutSubtreeIfNeeded()
        if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
        return host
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
        if let value = property("accessibilityIdentifier", of: node) as? String, !value.isEmpty {
            return value
        }
        return nil
    }

    private func isSelected(_ node: NSObject) -> Bool {
        if let accessible = node as? any NSAccessibilityProtocol, accessible.isAccessibilitySelected() {
            return true
        }
        let selector = NSSelectorFromString("isAccessibilitySelected")
        guard node.responds(to: selector) else { return false }
        typealias Getter = @convention(c) (AnyObject, Selector) -> Bool
        let getter = unsafeBitCast(node.method(for: selector), to: Getter.self)
        return getter(node, selector)
    }

    private func accessibilityChildren(of node: NSObject) -> [Any] {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityChildren() ?? []
        }
        return property("accessibilityChildren", of: node) as? [Any] ?? []
    }

    private func property(_ name: String, of node: NSObject) -> Any? {
        let selector = NSSelectorFromString(name)
        guard node.responds(to: selector) else { return nil }
        return node.perform(selector)?.takeUnretainedValue()
    }
}
