import SwiftUI

/// A "not yet" question (`yes_no_wait`), whose No creates a task only a
/// person completes. Capture before and after against the respective builds.
@MainActor
enum HumanGateQuestionComponentScene {
    static let scene = ComponentCaptureScene(
        name: "human-gate-question",
        summary: "Not-yet questions: No creates a named task for a person and the work waits",
        defaultSize: CGSize(width: 640, height: 820),
        states: ["inline", "expanded", "disabled-inline", "disabled-expanded"],
        makeView: { context in
            let disabled = context.state?.hasPrefix("disabled") == true
            let expanded = context.state?.hasSuffix("expanded") == true
            let question = question(gated: !disabled)
            return AnyView(VStack(alignment: .leading, spacing: 12) {
                if expanded {
                    OperatorQuestionFullView(question: question, detailsExpanded: true)
                } else {
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: question))
                        .padding(12)
                        .frame(width: 320)
                        .background(RoundedRectangle(cornerRadius: 8).fill(Color(nsColor: .controlBackgroundColor)))
                }
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    static func question(gated: Bool) -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(
            questionID: "oq_capture_gate",
            text: "Can the vendor integration go live now?",
            explanation: """
            Context:
            The integration is built and tested, but the vendor contract is not signed yet.
            Yes:
            The worker turns the integration on now and opens the pull request.
            No:
            \(gated ? "A task for a person to get the contract signed is created; this work waits for it and does not start again until it is done." : "Human confirmation tasks are disabled. No restarts the worker with your answer; it does not create a task or wait for a person.")
            Recommendation:
            I recommend No because the integration must not go live before the contract is signed.
            Details:
            The contract is tracked by the legal team; nothing in the repository can sign it.
            """,
            askedAt: "1790000000",
            answerInFlight: false,
            errorMessage: nil,
            runSummary: "Built the integration and its tests; stopped before enabling it in production.",
            prerequisiteTask: gated ? PrerequisiteTaskProposal(
                name: "Sign the vendor contract",
                brief: "Get legal to countersign the vendor contract, then mark this task done so the integration can go live.",
                confirmedByPerson: true
            ) : nil
        )
    }
}
