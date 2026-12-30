import BossClientProtocol
import XCTest

@testable import BossIOS

@MainActor
final class OwnerQuestionStuckPlanTests: XCTestCase {
    func testQuestionTextKeepsSingleNewlinesAndChatRepliesDoNot() throws {
        let source = "Why: the first line.\nWhat you give up: the second."

        let question = try PhoneMarkdownParser(
            plainTextUnopenableLinks: false, preservesLineBreaks: true
        ).attributedString(for: source)
        XCTAssertEqual(String(question.characters), source)

        let reply = try PhoneMarkdownParser(plainTextUnopenableLinks: false).attributedString(for: source)
        XCTAssertFalse(String(reply.characters).contains("\n"))
    }

    func testAWaitingStuckPlanQuestionSplitsAndKeepsItsChoices() throws {
        let question = try XCTUnwrap(
            FixtureBoardTransport.fullQuestions(for: FixtureBoardTransport.questionStuckPlanRootID).first)

        let plan = try XCTUnwrap(OwnerQuestionFormatting.stuckPlan(for: question))
        XCTAssertEqual(plan.choiceEffects.map(\.choice), question.choices)
        XCTAssertEqual(OwnerQuestionFormatting.recommendedChoice(for: question), plan.recommended)
        // The open findings have their own row, so "Details" does not repeat them.
        XCTAssertTrue(plan.passages.contains { $0.kind == .findings })
        XCTAssertNil(OwnerQuestionFormatting.technicalDetails(for: question))
    }

    func testTheStuckPlanCaptureSceneOpensItsWorkItem() async throws {
        let transport = FixtureBoardTransport(
            capabilities: [BoardCapabilities.ownerQuestions], scene: .questionStuckPlan)
        let item = try await transport.getWorkItem(
            workItemID: FixtureBoardTransport.questionStuckPlanRootID)
        XCTAssertEqual(item.ownerQuestions.map(\.questionID), ["oq-stuck-plan"])
    }
}
