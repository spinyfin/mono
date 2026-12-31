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
        states: ["full", "expanded", "card"],
        makeView: { context in
            let question = try presentation(fixtureFile: context.fixtureFile)
            let body: AnyView =
                switch context.state {
                case "card": AnyView(OperatorQuestionBody(question: question).padding(12))
                case "expanded":
                    AnyView(
                        OperatorQuestionFullView(
                            question: question,
                            detailsExpanded: true,
                            passagesExpanded: true,
                            maxHeight: context.size.height
                        ))
                default: AnyView(OperatorQuestionFullView(question: question))
                }
            return AnyView(
                body
                    .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        }
    )

    private static func presentation(fixtureFile: String?) throws -> OperatorQuestionPresentation {
        guard let fixtureFile else { throw CocoaError(.fileNoSuchFile) }
        let data = try Data(contentsOf: URL(fileURLWithPath: fixtureFile))
        guard var payload = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw CocoaError(.fileReadCorruptFile)
        }
        payload["id"] = "fixture"
        payload["asked_at"] = ""
        payload["execution_id"] = "fixture"
        if payload["answer_type"] == nil { payload["answer_type"] = ["kind": "yes_no"] }
        guard let question = OperatorQuestion.parse(payload) else { throw CocoaError(.fileReadCorruptFile) }
        return OperatorQuestionPresentation(
            question: question,
            answerInFlight: false,
            errorMessage: nil
        )
    }
}
