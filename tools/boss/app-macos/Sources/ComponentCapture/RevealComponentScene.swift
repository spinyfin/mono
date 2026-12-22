import SwiftUI

/// Exercise real reveal events and render the resulting board and notice.
@MainActor
enum RevealComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-reveal",
        summary: "Targeted Done reveal, hidden project, Navigator fallback and read errors",
        defaultSize: CGSize(width: 1900, height: 650),
        states: ["single", "multiple", "archived-project", "navigator", "deleted", "incomplete"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let state = context.state ?? "single"
            let product = WorkProduct(
                id: "prod_capture", name: "Example", slug: "example", description: "",
                repoRemoteURL: nil, status: "active", createdAt: "1", updatedAt: "1"
            )
            let project = WorkProject(
                id: "proj_capture", productID: product.id, name: "Previous release", slug: "previous",
                description: "", goal: "", status: "archived", priority: "medium",
                createdAt: "1", updatedAt: "1"
            )
            let stamp = String(Int64(Date().addingTimeInterval(-86_400).timeIntervalSince1970))
            var target = WorkTask(
                id: "task_capture", productID: product.id,
                projectID: state == "archived-project" ? project.id : nil, kind: "chore",
                name: "Restore the selected work item", description: "Completed work revealed directly from a link.",
                status: "done", priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
                createdAt: stamp, updatedAt: stamp
            )
            target.completedAt = stamp
            model.products = [product]
            model.selectedWorkProductID = product.id
            model.navigator.mode = .kanban
            let selection = WorkDoneSelection()
            var siblings: [WorkTask] = []
            if state == "multiple" {
                var sibling = WorkTask(
                    id: "task_other", productID: product.id, projectID: nil, kind: "chore",
                    name: "Keep keyboard navigation consistent", description: "", status: "done",
                    priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
                    createdAt: stamp, updatedAt: stamp
                )
                sibling.completedAt = stamp
                siblings = [sibling]
            }
            model.applyEventForTest(.workTree(
                product: product, projects: state == "archived-project" ? [project] : [],
                tasks: [], chores: siblings, taskRuntimes: [], dependencies: [], ideas: [],
                doneMetadata: WorkDoneMetadata(selection: selection, summaries: [
                    WorkDoneSummary(["id": "yesterday", "expanded": false, "total_count": 2, "chore_count": 2])!
                ])
            ))
            model.isConnected = true
            model.engine.simulateConnectedForTesting = true
            // Hold the normal deadline so captures can show the pending state.
            model.revealDeadlineScheduler = { _ in }
            if state == "navigator" { model.navigator.mode = .navigator }
            model.noteWorkTreeRequested(productID: product.id, requestID: "unrelated-tree")
            _ = model.revealWorkCard(target.id, productID: product.id) { [weak model] result in
                if case .failure(.internalFailure(let reason)) = result {
                    model?.applyEventForTest(.workError(message: "reveal_work_item: " + reason, requestId: "capture-reveal"))
                }
            }
            if state == "navigator", let requestID = model.doneHistoryReveal.requestID {
                target.sourceAutomationId = "capture-automation"
                model.receiveDoneHistory(WorkDoneHistoryPage(
                    productID: product.id, rootIDs: [target.id], tasks: [target], runtimes: [], nextCursor: nil
                ), requestID: requestID)
            }
            if let requestID = model.revealLookup.requestID {
                let missing = state == "deleted" || state == "incomplete"
                model.applyEventForTest(.workRuntimePatch(
                    productId: product.id,
                    cards: missing ? [] : [WorkRuntimePatchCard(
                        item: .chore(target), runtime: WorkTaskRuntime(
                            workItemID: target.id, executionStatus: nil, runStatus: nil, executionID: nil,
                            dispatchWaitReason: nil, dispatchWaitSince: nil
                        )
                    )],
                    absent: missing ? [target.id] : [], isComplete: state != "incomplete",
                    requestId: requestID, revision: 10
                ))
            }
            if state != "single", state != "multiple" {
                model.failBoardRead(requestID: "unrelated-tree")
            }
            if model.revealScrollTarget == target.id {
                model.confirmReveal(cardID: target.id, generation: model.revealGeneration)
            }
            return AnyView(VStack(spacing: 0) {
                if let message = model.workErrorMessage {
                    WorkNoticeBanner(message: message, onDismiss: model.dismissWorkErrorMessage)
                }
                WorkBoardView(model: model, style: .minimal)
            }.background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
