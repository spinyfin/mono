import SwiftUI

/// The owner card raised when a project plan review reaches its round limit,
/// as the board card and as the full-question sheet. The question is engine
/// text, so it is read from the fixture file: `{"text": …, "explanation": …}`.
@MainActor
enum PlanReviewLimitComponentScene {
    static let scene = ComponentCaptureScene(
        name: "plan-review-limit",
        summary: "Plan review round-limit owner question (fixture: text, explanation)",
        defaultSize: CGSize(width: 560, height: 900),
        states: ["full", "card"],
        makeView: { context in
            let question = try presentation(fixtureFile: context.fixtureFile)
            let body: AnyView =
                context.state == "card"
                ? AnyView(OperatorQuestionBody(question: question).padding(12))
                : AnyView(OperatorQuestionFullView(question: question))
            return AnyView(
                body
                    .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )

    private struct Fixture: Decodable {
        let text: String
        let explanation: String
    }

    private static func presentation(fixtureFile: String?) throws -> OperatorQuestionPresentation {
        guard let fixtureFile else { throw CocoaError(.fileNoSuchFile) }
        let fixture = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: URL(fileURLWithPath: fixtureFile)))
        return OperatorQuestionPresentation(
            questionID: "fixture",
            text: fixture.text,
            explanation: fixture.explanation,
            askedAt: "",
            answerInFlight: false,
            errorMessage: nil
        )
    }
}
