import SwiftUI

/// A Needs Attention card and its full-question sheet for each kind of open
/// question, decoded from the engine's wire payload through the same parser
/// the app uses, so a kind the parser drops renders exactly as it would on
/// the board.
@MainActor
enum OperatorQuestionKindsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "operator-question-kinds",
        summary: "Needs Attention card and full question for yes/no, multiple-choice, prompt, and design questions",
        defaultSize: CGSize(width: 600, height: 760),
        states: [
            "yes-no-wait-card", "yes-no-wait-popover",
            "multiple-choice-card", "multiple-choice-popover",
            "prompt-card", "prompt-popover",
            "design-yes-no-card", "design-yes-no-popover",
        ],
        makeView: { context in
            let state = context.state ?? "yes-no-wait-card"
            let task = task(for: state)
            let column: WorkBoardColumnKey = .review
            return AnyView(VStack(alignment: .leading, spacing: 18) {
                if state.hasSuffix("popover") {
                    if let question = task.operatorQuestion {
                        OperatorQuestionFullView(
                            question: OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil)
                        )
                    } else {
                        Text("No question to show: the app did not decode this question.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                } else {
                    WorkBoardCardView(
                        snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                            column: column, projectName: "Remote build cache",
                            liveStatus: WorkCardLiveStatus.resolve(task: task, column: column, runtime: nil, liveState: nil),
                            showsTerminalButton: false)),
                        onOpenTerminal: {}
                    )
                    .frame(width: 320)
                }
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    static func task(for state: String) -> WorkTask {
        let isDesign = state.hasPrefix("design-")
        var task = WorkTask(
            id: "capture-question-kind", productID: "fixture", projectID: "project_fixture",
            kind: isDesign ? "design" : "project_task",
            name: isDesign ? "Design remote execution" : "Answer needed to continue",
            description: "Move remote execution onto the forked NativeLink build.",
            status: isDesign ? "in_review" : "blocked", priority: "high", ordinal: 1,
            prURL: nil, deletedAt: nil, createdAt: "1797460000", updatedAt: "1797460000")
        if !isDesign {
            task.blockedReason = "awaiting_operator_answer"
            task.blockedDetail = "Worker is waiting for an answer."
        }
        task.operatorQuestion = OperatorQuestion.parse(wirePayload(for: state))
        return task
    }

    /// The `operator_question` object exactly as the engine sends it.
    static func wirePayload(for state: String) -> [String: Any] {
        var payload: [String: Any] = [
            "id": "oq_capture_kind",
            "asked_at": "1797460000",
            "execution_id": "capture-worker",
        ]
        if state.hasPrefix("multiple-choice") {
            payload["text"] = "Which rollout should the cache migration use?"
            payload["answer_type"] = [
                "kind": "multiple_choice",
                "choices": ["Gradual", "All at once"],
            ] as [String: Any]
            payload["explanation"] = "Context:\nGradual moves one pool a day; All at once moves every pool tonight.\nRecommendation:\nGradual, so a bad cache only affects one pool.\nDetails:\nPools: linux-x86, linux-arm, macos."
        } else if state.hasPrefix("prompt") || state.hasPrefix("design-") && state.contains("prompt") {
            payload["text"] = "What timeout should the worker use?"
            payload["answer_type"] = ["kind": "prompt"]
            payload["explanation"] = "Context:\ntimeouts\n\nRecommendation:\n30s, matching the existing GitHub client."
            payload["question_kind"] = "design"
        } else if state.hasPrefix("design-") {
            payload["text"] = "Gate extraction behind a flag?"
            payload["answer_type"] = ["kind": "yes_no"]
            payload["explanation"] = "Context:\nrollout\n\nRecommendation:\nYes, so the change can be turned off."
            payload["question_kind"] = "design"
        } else {
            payload["text"] = "Have you pushed our NativeLink changes to the fork yet?"
            payload["answer_type"] = [
                "kind": "yes_no_wait",
                "name": "Push our NativeLink changes to the fork",
                "brief": "Push the local NativeLink branch to the team fork and confirm CI picked up the new tag.",
            ]
            payload["explanation"] = "Context:\nThe build switch needs our NativeLink changes on the fork before it can pin them.\nYes:\nThe work continues now and pins the fork's latest tag.\nNo:\nA confirmation step is added for a person to push the changes; this work waits until it is done.\nRecommendation:\nNo. The fork does not have the changes yet.\nDetails:\nThe fork's newest tag predates the scheduler patch."
        }
        return payload
    }
}
