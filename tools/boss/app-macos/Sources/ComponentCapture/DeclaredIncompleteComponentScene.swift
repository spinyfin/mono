import SwiftUI

@MainActor
enum DeclaredIncompleteComponentScene {
    static let summary = "The brief does not say which audiences can see the decision.\nPlease clarify the intended reach before implementation."
    static let scene = ComponentCaptureScene(
        name: "declared-incomplete",
        summary: "A stopped autostart row before and after coordinator and owner review",
        defaultSize: CGSize(width: 600, height: 720),
        states: ["before", "coordinator", "owner", "editing", "details", "short", "long", "long-expanded", "no-reason", "assessment"],
        makeView: { context in
            let state = context.state ?? "owner"
            let task = task(state: state)
            let runtime = WorkTaskRuntime(
                workItemID: task.id, executionStatus: "failed", runStatus: "failed",
                executionID: "capture-worker", dispatchRetryAt: nil,
                dispatchWaitReason: state == "before" ? "run_ended" : nil,
                dispatchWaitSince: nil,
                dispatchWaitLabel: state == "before" ? "its last run ended; start it again to queue a new run" : nil)
            let column: WorkBoardColumnKey = ["owner", "details"].contains(state) ? .review : .doing
            return AnyView(VStack(alignment: .leading, spacing: 18) {
                if ["details", "short", "long", "long-expanded", "no-reason", "assessment"].contains(state), let question = task.operatorQuestion {
                    OperatorQuestionFullView(
                        question: OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil),
                        detailsExpanded: state == "details", stoppedReasonExpanded: state == "long-expanded")
                } else {
                    WorkBoardCardView(snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                        column: column, projectName: "Human attention", runtime: runtime,
                        liveStatus: WorkCardLiveStatus.resolve(task: task, column: column, runtime: runtime, liveState: nil),
                        showsTerminalButton: false)), onOpenTerminal: {})
                }
                if state == "editing" {
                    WorkItemBriefEditor(documentID: task.id, title: "Brief", source: task.description,
                        draft: .constant(task.description + "\nShow decisions to the project owner."),
                        isEditing: true, remoteChanged: false, readOnly: false, saveLabel: "Save and re-run",
                        onEdit: {}, onCancel: {}, onSave: {}, onReload: {})
                }
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    static func task(state: String) -> WorkTask {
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
                : "Review the worker's explanation before choosing."
            task.operatorQuestion = OperatorQuestion(
                id: "oq_incomplete_capture",
                text: "The worker could not finish. What should the next run do differently?",
                answerType: .multipleChoice,
                explanation: "Context:\nThe worker stopped before finishing and did not ask a specific question. Running it again unchanged would stop at the same point.\nSend answer:\nWhat you type is added to this item's brief and a new run is queued.\nPark:\nThe item is parked and no new run starts.\nRecommendation:\n\(recommendation)\nDetails:\nWorker explanation (verbatim):\n" + reason,
                askedAt: "1797460000", executionID: "capture-worker", runSummary: reason,
                choices: ["Send answer", "Park"], replyChoice: "Send answer")
        }
        if state == "assessment" {
            task.operatorQuestion?.provenance = OperatorQuestionProvenance(
                gatekeeperEventID: "capture-review", origin: .rewritten,
                decisionSummary: "A re-run with the same brief is likely to stop again. Clarify the intended audience before retrying.")
        }
        return task
    }
}
