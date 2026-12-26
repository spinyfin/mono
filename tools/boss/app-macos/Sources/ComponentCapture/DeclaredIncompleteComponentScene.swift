import SwiftUI

@MainActor
enum DeclaredIncompleteComponentScene {
    static let summary = "The brief does not say which audiences can see the decision.\nPlease clarify the intended reach before implementation."
    static let scene = ComponentCaptureScene(
        name: "declared-incomplete",
        summary: "A stopped autostart row before and after coordinator and owner review",
        defaultSize: CGSize(width: 600, height: 720),
        states: ["before", "coordinator", "owner", "editing", "details", "short", "long", "long-expanded", "no-reason", "assessment", "bound-pr", "draft-pr", "forwarded"],
        makeView: { context in
            let state = context.state ?? "owner"
            let task = task(state: state)
            let runtime = WorkTaskRuntime(
                workItemID: task.id, executionStatus: "failed", runStatus: "failed",
                executionID: "capture-worker", dispatchRetryAt: nil,
                dispatchWaitReason: state == "before" ? "run_ended" : nil,
                dispatchWaitSince: nil,
                dispatchWaitLabel: state == "before" ? "its last run ended; start it again to queue a new run" : nil)
            let column: WorkBoardColumnKey = ["owner", "details", "bound-pr", "draft-pr"].contains(state) ? .review : .doing
            return AnyView(VStack(alignment: .leading, spacing: 18) {
                if ["details", "short", "long", "long-expanded", "no-reason", "assessment", "forwarded"].contains(state), let question = task.operatorQuestion {
                    OperatorQuestionFullView(
                        question: OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil),
                        detailsExpanded: ["details", "forwarded"].contains(state), originalExpanded: state == "forwarded", stoppedReasonExpanded: ["details", "long-expanded", "forwarded"].contains(state))
                } else {
                    WorkBoardCardView(snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                        column: column, projectName: "Human attention", runtime: runtime,
                        liveStatus: WorkCardLiveStatus.resolve(task: task, column: column, runtime: runtime, liveState: nil),
                        showsTerminalButton: false)), onOpenTerminal: {})
                }
                if state == "editing" {
                    WorkItemBriefEditor(documentID: task.id, title: "Brief", source: task.description,
                        draft: .constant(task.description + "\nShow decisions to the project owner."),
                        isEditing: true, remoteChanged: false, readOnly: false, saveLabel: "Save and continue",
                        onEdit: {}, onCancel: {}, onSave: {}, onReload: {})
                }
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    static func task(state: String) -> WorkTask {
        if ["bound-pr", "draft-pr"].contains(state) {
            var task = task(state: "owner")
            task.operatorQuestion = OperatorQuestion(
                id: "oq_incomplete_capture", text: "The worker could not finish. What should happen next?",
                answerType: .multipleChoice,
                explanation: "Context:\nThe worker could not finish validation.\nContinue on PR:\nAdd instructions to the brief; saving creates a revision on the same PR.\nPark:\nKeep the work without starting another run.\nRecommendation:\nAddress the missing test service before continuing.\nDetails:\nThe CI test service is unavailable on the build machines.",
                askedAt: "1797460000", executionID: "capture-worker",
                runSummary: "CI needs a test service that is not configured on the build machines.\nUse the existing test fixture before continuing validation.",
                choices: ["Continue on PR", "Park"])
            task.blockedDetail = "Worker could not finish:\n" + (task.operatorQuestion?.runSummary ?? "")
            task.prURL = "https://github.com/spinyfin/mono/pull/5610"
            task.name = "Continue the import service integration"
            return task
        }
        var task = WorkTask(id: "capture-incomplete", productID: "fixture", projectID: nil, kind: "project_task",
                            name: "Re-scope human attention around reach, load and autonomy",
                            description: "Clarify how decision reach affects owner attention and background review.",
                            status: state == "before" ? "todo" : "blocked", priority: "high", ordinal: 1,
                            prURL: nil, deletedAt: nil, createdAt: "1797460000", updatedAt: "1797460000")
        task.autostart = state == "before"
        task.blockedReason = state == "before" ? nil : state == "coordinator" ? "awaiting_gatekeeper"
            : state == "editing" ? "awaiting_brief_edit" : "awaiting_operator_answer"
        task.blockedDetail = state == "before" ? nil : "Worker could not finish:\n" + summary
        if !["before", "coordinator", "editing"].contains(state) {
            let reason = state == "no-reason" ? "" : state.hasPrefix("long") ? String(repeating: summary + "\n", count: 5) : summary
            let recommendation = state == "assessment"
                ? "A re-run with the same brief is likely to stop again. Clarify the intended audience before retrying."
                : "Review the worker's explanation before choosing whether the brief needs to change."
            task.operatorQuestion = OperatorQuestion(
                id: "oq_incomplete_capture", text: "The worker could not finish. What should happen next?",
                answerType: .multipleChoice,
                explanation: state == "forwarded" ? "Context:\nThe worker could not finish.\nRecommendation:\nClarify the intended audience before retrying." : "Context:\nRe-run as is queues a run with the current brief. Edit brief and re-run opens the editor; saving a changed brief queues the run. Park keeps the row without starting more work.\nRecommendation:\n\(recommendation)\nDetails:\nWorker explanation (verbatim):\n" + reason,
                askedAt: "1797460000", executionID: "capture-worker", runSummary: reason,
                choices: ["Re-run as is", "Edit brief and re-run", "Park"])
        }
        if ["assessment", "forwarded"].contains(state), let original = task.operatorQuestion {
            task.operatorQuestion?.provenance = OperatorQuestionProvenance(
                gatekeeperEventID: "capture-review", origin: .rewritten,
                decisionSummary: "A re-run with the same brief is likely to stop again. Clarify the intended audience before retrying.",
                originalQuestion: state == "forwarded"
                    ? .init(text: "The worker stopped.", explanation: "The intended audience is unspecified.", runSummary: original.runSummary) : nil,
                forwardedRewrite: state == "forwarded")
            if state == "forwarded" {
                task.operatorQuestion?.runSummary = nil
            }
        }
        return task
    }
}
